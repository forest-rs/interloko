# Arbeto

Arbeto requires Rust 1.91 or newer.

Arbeto is a `no_std` parser for composable grammars. Write a grammar, add
or remove alternatives in separate layers, and inspect the resulting parse
tree. Each match carries byte spans into the original source.

Arbeto uses `alloc`. The host decides how to interpret actions, build its
own syntax tree, and present diagnostics.

Use `.arbeto` for grammar source files. Interloko's bundled grammar resources
now use this extension. Update any file paths and stored resource identifiers
that refer to the previous `.grammar` names. The source syntax is unchanged.

```toml
[dependencies]
arbeto = "0.1"
```

## Quick Example

Parse a tiny grammar, match a source region, and inspect the parse tree:

```rust
use arbeto::{Span, Grammar};

let grammar = r"
    grammar records
        rule field = name `:` type-name
        rule name = [A-Za-z_]+
        rule type-name = `<` name `>`
    end
";

let grammar = Grammar::compile(grammar).unwrap();
let parse = grammar.parser().parse("field", "radius: <integer>", 100)
    .expect("field should parse");

let field = parse.matched().unwrap();
assert_eq!(field.name(), Some("field"));
assert_eq!(field.span(), Span::new(100, 117));
assert_eq!(field.text(), "radius: <integer>");
assert!(field.named_children().any(|node| node.is_rule("name")));
```

### Choosing the output

- Use [`Parser::parse`] for a tree you can explore and revisit.
- Use [`Parser::visit`] to feed a Rowan builder or rewrite tokens
  while preserving comments and whitespace. Your visitor sees only the
  final syntax and receives nothing if parsing fails.
- Use [`Parser::reduce`] to build your own values from named rules.
  [`CollectInto`] handles rollback for a vector, as in this reference index.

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

For a nested index, implement [`Reducer`] to combine children when their
parent finishes. The matcher handles direct left recursion and decides
which results it can reuse. Backtracking may repeat callbacks, so keep
effects reversible until success. A [work limit](Parser::set_reduction_limit)
guards against excessive retries.

### Highlighting

Compile [`Selectors`] once for a grammar. A selector like
`call:callee @function` distinguishes a function name from other uses
of the same identifier rule. [`highlight::visit`] streams spans from
a successful parse. [`highlight::visit_tree`] also works on recovered
syntax and subtrees. Both report byte offsets in the original file.

### Formatting

Enable the `format` feature to build layouts with line breaks, indentation
and alternatives. `arbeto::format::render` checks that changes preserve
syntax and a second pass leaves the result unchanged. Use
`arbeto::format::FormatEdits` for range edits and cursor mapping.
Formatting works with `no_std` and `alloc`.

### Parsing multiple regions

When the host already knows the boundaries of independent records, use
[`Document`] to keep their syntax across revisions. [`Document::update`]
checks the new span map, compares complete records and parses the changed
window. Reused records keep their syntax and shift their errors to the new
file offsets. Include delimiters that the grammar inspects, such as the
line containing `.` after a LambdaMOO verb. An incomplete record needs a
new boundary from the host before it can be parsed safely in isolation.

When a single region contains many statements, [`Document::with_subtrees`]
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

[`Document::region_for_edit`] looks up an edit by its old byte range.
An insertion between adjacent records is ambiguous. Use the host's
framing rules to resolve it or supply an updated region map.
[`Document::replace_region`] accepts the new text of one existing record.
A length change shifts later spans and diagnostics automatically. Continue
using [`Document::update`] when inserting or removing records, changing
gaps, or when an edit might change where the next record starts in the grammar.

For a file of independent records, create one [`Parser`](crate::Parser) with
[`Grammar::parser`]. Each record gets fresh matching state and its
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

Use [`Parser::parse`] for a strict match, [`Parser::inspect`] to
inspect partial results, or [`Parser::visit`] to drive an external
builder. Drop the parser or call `parser.release_storage()` to free buffers.

### Migrating to indexed syntax

`CompiledGrammar` is now [`Grammar`]. The borrowed `SyntaxTree` is now
[`Parse`], with its diagnostics and metrics. Call [`Parse::into_tree`]
(formerly `into_snapshot`) to keep the source and index in a [`SyntaxTree`]
(formerly `SyntaxSnapshot`). Both expose [`SyntaxNode`] (formerly
`SyntaxCursor`). Match on [`SyntaxKind`] and [`SyntaxRole`] in place of
`RuleNodeKind` and `RuleNodeRole`.

Compile once and create a parser with `grammar.parser()`. Replace
`interpret_region` and `interpret_region_compiled` with `parser.parse`.
Replace the `inspect_region` family and the old lossless inspection APIs
with `parser.inspect`. Both return the same indexed syntax on success.
Use `grammar.diagnose(...)` in place of `interpret_rule_error` and its
compiled variant. The former `ParseReport::error` corresponds to
`tree.errors.first()`.

The recursive `RuleNode` projection is gone. Use `tree.matched()` for the
requested rule and `tree.root()` for the entire region, including trivia
and unparsed bytes. Use `node.children()` for all children, `named_children()`
for rules and tokens, and `element()` for bindings, labels and origins.
For the old rule counts, group a `walk()` by `node.name()` or `node.element().kind`.
Use `node.action(&grammar)` to resolve actions by declaration.

## Concepts

Syntax parsing and lossless visits use selective packrat memoization.
Rules shared by alternatives are cached immediately. A rule used in one
alternative can run directly until the parser calls it again at the same
or an earlier byte. Simple tokens can run as one scan.

Reduction keeps at most one recent result per declaration. It can reuse a result
when the match left the output unchanged and the reducer is still in
the same state. Repeating a match that produced values rebuilds them.

The parser keeps suspended rule calls,
parameter substitutions and left-recursive choices in reusable buffers.
Input nesting grows those buffers without adding a Rust stack frame per
call. [`Parser::release_storage`] releases their capacity. This applies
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
[`ReduceError::Cycle`] because the result would depend on the active path.

Parametric applications take exactly the declared arguments. They inline
their children unless a matched branch has a label or action. They respect
the target rule's trivia mode, excluded text and
cut boundary. Argument expressions resolve in the caller's grammar. Re-entering
the same application site without consuming input on a chain of calls fails
that path. Forwarding a parameter returns to its original caller, so finite
nesting such as `id<id<digit>>` works.

- **Grammar source**: a compact line-oriented format passed to
  [`parse_grammar_source`] with `grammar`, `rule`, and `end` lines.
- **Rule expression**: [`RuleExpression`] data such as rule references,
  literals, character classes, choices, repetitions, and transforms.
- **Parse tree**: a [`SyntaxNode`] tree returned by [`Parser::parse`].
- **Node role**: [`SyntaxRole`] classification that separates named grammar
  rules from anonymous literal, character-class, and opaque-region nodes.
- **Rule annotation**: inert [`RuleAnnotation`] metadata attached to a rule
  header with `@name` or `@name=value`.
- **Action descriptor**: inert [`GrammarAction`] data attached with
  `=> action(...)`; this crate parses it but does not execute it.
- **Caller policy**: language-specific behavior, such as reserved words, supplied
  by the caller through [`SourceAuthoredRule::with_excluded_text`] rather than
  built into this crate.

## Grammar Source

[`Grammar::compile`] checks the source and links rule references. It
accepts named and headerless grammars. To inspect a partial grammar,
[`parse_grammar_source`] returns the header, rules and diagnostics together.
It replaces `parse_grammar_source_full` and `parse_grammar_source_with_diagnostics`.
For caller-supplied rules, put them in [`ParsedGrammarSource::rules`] and
call [`Grammar::from_source`]. Use [`Grammar::compose`] or
[`Grammar::push_layer`] in place of the parent constructors. Compilation
and composition now return [`GrammarError`] (formerly `GrammarInheritanceError`).
They run the previous `validate`, `validate_inheritance` and
`validate_parametric_arity` checks automatically. Declare a single header
before any rules and set its name before compilation instead of using
`with_name`.

When migrating existing grammars, check for
`invalid-parameters` (missing or repeated formal names), `invalid-expression`
(for example, an empty choice branch), and `invalid-action` (a malformed
descriptor). Action parsing now rejects the whole descriptor if an argument
is malformed, including nested fields. Use an explicit empty literal when
an alternative should consume nothing.

The source format is intentionally small:

```text
grammar tiny
rule word = `a` | `b`
rule maybe-word = word?
rule words = word+
end
```

Place modifiers after the rule name and before the definition operator.
Use `local` to bind a helper where its caller was defined. Use `raw`
to disable whitespace and `//` comment skipping at the rule boundary and
before literals in the body. Called rules keep their own trivia modes.
The modifiers can be combined, as in `rule digit raw local = [0-9]`.

```text
grammar strings
rule string-literal raw = `"` until(`"`) `"`
end
```

### Choosing which rules appear in the tree

Use at most one shape modifier per rule. It controls the syntax that a
successful call contributes to its parent. Recognition, trivia policy and
source coordinates stay the same.

```rust
use arbeto::{Grammar};

let grammar = Grammar::compile(
    "grammar expressions
     rule line = sum `;`
     rule sum collapse = atom (`+` atom)*
     rule atom inline = word | number
     rule word raw token = [a-z]+
     rule number raw token = [0-9]+
     end",
).unwrap();
let mut parser = grammar.parser();
let simple = parser.parse("line", "foo;", 0).unwrap();
assert!(simple.root().find_rule("sum").is_none());
assert_eq!(simple.root().find_rule("word").unwrap().text(), "foo");

let text = "foo + 1;";
let parsed = parser.parse("line", text, 0).unwrap();
assert_eq!(parsed.root().find_rule("sum").unwrap().text(), "foo + 1");
assert_eq!(parsed.root().leaves().map(|n| n.text()).collect::<String>(), text);
```

- `inline` passes the matched children through in source order. A binding on
  the call applies to each child, as it does for a grouped expression.
- `collapse` reuses a single unbound child if it covers the entire match.
  Operators, delimiters and additional children keep the branch visible.
- `token` emits one [named leaf](SyntaxKind::Token). It keeps its spelling,
  span and rule metadata. Its interior is opaque, including any bindings
  and trivia. Use `raw` separately to disable implicit trivia skipping.

The requested root keeps its name. A winning label, action or rule annotation
also preserves a branch that would otherwise disappear. An edit with `+=` or
`-=` inherits the shape unless the edit supplies one. A replacement with
`:=` chooses its own shape.

Existing grammars keep their trees. In Rust, prefer [`SourceAuthoredRule::new`]
or add `shape: RuleShape::Node` to existing struct literals. Event consumers
receive a [`SyntaxEvent::Token`] for a named token, with no surrounding
start or finish events.

### Rule annotations

Write annotations before a rule, in its header, or both. Blank lines and
comments may intervene. The rule keeps annotations in source order. Their
meaning belongs to the consumer. An annotated branch retains its syntax
node so that consumers can find the declaration.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile("
    grammar records
    @role=record-field
    rule field @recovery-sync = name `:` name
    rule name = [a-z]+
    end
").unwrap();
let field = grammar.rule("field").unwrap();
assert_eq!(field.annotation_value("role"), Some("record-field"));
assert!(field.annotation("recovery-sync").is_some());
```

Supported expression forms include:

- rule references: `item`
- literals: `` `record` ``
- ASCII case-insensitive strings: `` i`prefix` ``. These consume exactly the
  indicated text without an implicit word boundary. Use
  `` i`if` ![A-Za-z_0-9] `` for a keyword followed by a non-identifier
  character or EOF. The leaf keeps the grammar spelling in `literal()` and
  the original input in `text`. Hosts inspecting expressions can handle
  [`RuleExpression::AsciiCaselessLiteral`] alongside ordinary literals.
- character classes: `[A-Za-z_]`, with negation `[^a-z]`, escapes
  (`\\`, `\]`, `\-`, `\n`, `\r`, `\t`), and ASCII shorthand classes
  (`\d`, `\D`, `\w`, `\W`, `\s`, `\S`). Use `\u{...}` with one to six hex
  digits for a Unicode scalar, including either end of a range such as
  `[\u{10000}-\u{EFFFF}]`. Escape the backslash to match a literal
  `\u{` sequence.
- sequence: `` name `:` type-name ``
- choice: `` `a` | `b` ``
- optional: `item?`
- one-or-more: `item+`
- zero-or-more: `item*`
- positive lookahead: `&item` (match without consuming)
- negative lookahead: `!item` (fail when `item` would match)
- committed-choice cut: `^item` (once `item` matches inside a `|` choice
  alternative, sibling alternatives are no longer tried)
- opaque regions: `` until(`end`) ``
- transforms: `item => emit-item(name: name)`

### Named alternatives

Give a top-level branch a name with a trailing `#label` before the next
`|` or the rule's action. Labels are optional and local to a rule.

Construct labeled branches with [`RuleExpression::alternative`] in Rust.

```text
rule expr = lhs:expr `+` digit #add | digit #atom
rule digit = [0-9]
```

For `1+2`, the root's `element().alternative_name` is `Some("add")`.
The child captured as `lhs` has label `atom`. A label identifies a branch
even when it matches no children. It never introduces a capture. Owned
trees preserve the label too.

Use [`Grammar::named_alternatives`] to inspect labels in priority
order, including their grammar of origin. An extension (`+=`) cannot
reuse an inherited label. Replacement (`:=`) starts a new set.

Adding a label or action to an inlined parametric branch creates a rule
node for that branch. Code that visits [`RuleExpression`]
directly should descend into [`RuleExpression::Alternative`]. Source
diagnostics report malformed or nested labels and duplicate names.

### Lookahead and cuts

The lookahead and cut prefixes bind looser than the trailing repetition
operators, so `&item*` means `&(item*)`, not `(&item)*`. Whitespace between
the prefix and operand is not allowed; write `&item`, not `& item`. Cut's
commit is bounded by the innermost enclosing `|` choice: it does not bubble
past an optional, a repetition, an outer choice, or a rule boundary.

Transforms produce [`TransformOutput`] and optional [`GrammarAction`] values.
Use [`GrammarAction::argument`] for literal values and [`SyntaxNode::captures`]
to read the direct children selected by a named argument. Argument order
doesn't matter.

```rust
use arbeto::{
    Grammar, GrammarActionTerm,
    parse_grammar_source,
};

let source = parse_grammar_source(r"
    grammar example
        // Each repetition captures one keyword in source order.
        rule send = (part:keyword word)+ => send(public: true, selector: part*)
        rule keyword = [a-z]+ `:`
        rule word = [a-z]+
    end
");

let grammar = Grammar::compose(source, []).unwrap();
let tree = grammar.parser().parse("send", "at: i put: value", 0)
    .unwrap();
let node = tree.matched().unwrap();
let action = node.action(&grammar).unwrap();
assert_eq!(action.argument("public"), Some(&GrammarActionTerm::Bool(true)));
let parts = node.captures(action, "selector").unwrap();
assert_eq!(parts.map(|part| part.text()).collect::<String>(), "at:put:");
```

### Resolving the matched action

Use [`SyntaxNode::action`] with the compiled grammar that produced the
tree. The host interprets the action after matching, so backtracking
cannot run a discarded branch's effects.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar base
        rule value = [0-9]+ => integer()
    end
");

let words = parse_grammar_source(r"
    grammar words extends base
        rule value += [a-z]+ => word()
    end
");

let grammar = Grammar::compose(base, [words]).unwrap();
for (text, expected) in [("12", "integer"), ("hello", "word")] {
    let tree = grammar.parser().parse("value", text, 0).unwrap();
    let node = tree.matched().unwrap();
    assert_eq!(node.action(&grammar).unwrap().name, expected);
}
```

For retained syntax, pass the same grammar stack to [`SyntaxNode::action`].
The cursor resolves the declaration that contributed the winning branch.

## Parse Tree Inspection

[`SyntaxNode`] has small traversal and query helpers so callers can inspect parse
trees without parsing presentation labels such as `literal::` or `class:A-Z`.

```rust
use arbeto::{
    SyntaxRole, Span, Grammar,
};

let grammar = Grammar::compile(r"
    grammar fields
        rule field = name `:` type-name
        rule name = [A-Za-z_]+
        rule type-name = `<` name `>`
    end
").unwrap();

let parse = grammar.parser().parse("field", "radius: <integer>", 100)
    .expect("field should parse");

let field = parse.matched().unwrap();
assert_eq!(field.element().kind.role(), SyntaxRole::NamedRule);
assert_eq!(field.walk().filter(|n| n.is_rule("name")).count(), 2);
let colon = field.children().find(|n| n.element().kind.literal() == Some(":")).unwrap();
assert_eq!(colon.text(), ":");

let integer = field.smallest_covering_span(Span::new(109, 116)).unwrap();
assert_eq!(integer.name(), Some("name"));
assert_eq!(integer.text(), "integer");
```

## Parse Errors

Failures return a [`ParseError`] with a [`Span`] and a list of expected
fragments. The span points at the unexpected source fragment when one exists,
or at a zero-width expectation point at EOF. It uses the `source_offset`
supplied to [`Parser::parse`], so callers can parse embedded regions while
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

For tooling, [`Parser::inspect`] preserves a partial root when the root rule
matched but complete-region parsing failed on trailing input:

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

Indexed parses also expose [`ParseMetrics`].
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

### Inspecting lookahead

[`Parser::inspect_with_reads`] reports what each rule evaluation examined,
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

A rule that probes the end of the source sets [`RuleRead::read_eof`].
Appending text can change that result even when every byte in the range
stays the same.

## Configurable Trivia

By default, non-`raw` rules skip whitespace and `//` line comments
([`TriviaPolicy::Default`]). A grammar can customize trivia skipping by
defining a rule named `trivia` ([`TRIVIA_RULE_NAME`]), or by setting an
explicit [`TriviaPolicy`] on [`Grammar`] via
[`Grammar::with_trivia_policy`] (`TriviaPolicy::Rule("space")` for a
custom rule name, or `TriviaPolicy::None` to disable automatic skipping).

While skipping trivia, recursive trivia skipping is suspended. Matched
trivia appears as leaves between grammar children. Each step requires forward progress so
nullable or cyclic trivia rules cannot loop infinitely. Child grammars inherit
their parent's trivia policy unless they declare or override `trivia`.

```rust
use arbeto::{
    Grammar, TriviaPolicy,
};

let grammar = r"
    grammar hash_lang
        rule trivia raw = [\s] | `#` [^\n]*
        rule pair = name `:` name
        rule name = [A-Za-z_]+
    end
";

let compiled = Grammar::compile(grammar).unwrap();
assert_eq!(compiled.trivia_policy(), TriviaPolicy::Rule("trivia"));

let parse = compiled.parser().parse("pair",
    "# leading\nalpha # middle\n: beta # trailing",
    0,
)
.expect("custom # comments are skipped");
assert_eq!(parse.root().walk().filter(|n| n.is_rule("name")).count(), 2);
assert!(parse.root().find_rule("trivia").is_none());

// Default `//` comments are no longer treated as trivia.
assert!(compiled.parser().parse("pair", "// nope\nalpha: beta", 0).is_err());
```

### Lossless syntax trees

[`Parser::inspect`] retains the region in one indexed tree. Each
retained rule, token and grammar-defined trivia match carries its
[`SyntaxElement::origin`], even on an unlabeled branch without an action.
Resolve that ID against the same grammar stack. For code constructing
`SyntaxElement` values directly, supply `origin: None` for synthetic elements.

```rust
use arbeto::{Grammar};

let grammar = Grammar::compile(
    "rule name token = [a-z]+ | [0-9]+",
).unwrap();
let tree = grammar.parser().inspect("name", "42", 0);
let token = tree.root().children().next().unwrap().element();
let branch = token.origin.unwrap();
assert_eq!(branch.index, 1);
assert_eq!(grammar.declaration(branch.declaration).unwrap().name, "name");
```

Hosts that own a syntax tree can use [`Parser::visit`].
A builder receives balanced start and
finish events plus tokens, including trivia. Events carry byte spans,
grammar metadata and the actual source spelling. Failed parses emit nothing.

```rust
use arbeto::{Grammar, SyntaxEvent};

let grammar = Grammar::compile(r"
    rule word = i`example`
").unwrap();

let mut text = String::new();
grammar.parser().visit("word", " Example ", 40, |event| {
    if let SyntaxEvent::Token(token) = event {
        text.push_str(token.text);
    }
}).unwrap();
assert_eq!(text, " Example ");
```

Use [`Parser::inspect`] to keep whitespace and comments. The
region wrapper contains the original rule and any leading and trailing
trivia. Interior trivia appears between children. Prefer named captures
over child indices when switching from ordinary parsing. A skipped match
has role [`SyntaxRole::Trivia`] and carries the matched alternative label.
The default policy uses `whitespace` and `comment`. Custom grammars choose
their own labels.

```rust
use arbeto::{Grammar, SyntaxRole};

let grammar = Grammar::compile(r"
    rule trivia raw = [\s]+ #space | `#` [^\r\n]* #comment
    rule pair = word `+` word
    rule word = [a-z]+
").unwrap();

let source = "# π\r\nx + y  ";
let tree = grammar.parser().parse("pair", source, 20).unwrap();
let region = tree.root();
let comment = region.leaves()
    .find(|n| n.element().alternative_name == Some("comment"))
    .unwrap();
assert_eq!(comment.element().kind.role(), SyntaxRole::Trivia);
assert_eq!(region.text_at(comment.span()), Some("# π"));
assert_eq!(region.leaves().map(|n| n.text()).collect::<String>(), source);
```

[`SyntaxNode::text_at`] resolves a semantic object's span even if the region
starts partway through a file. [`SyntaxNode::path_to_offset`] finds
the chain of enclosing nodes at a byte position without allocating.

To find all recovery leaves, test `node.element().kind.role()` against
[`SyntaxRole::RecoveryError`]. A required first item missing at EOF or
a zero-width `@recover` fallback emits [`SyntaxKind::Missing`] with the
expected rule name. [`SyntaxKind::RecoveryError`] still marks skipped
input and failed regions. A missing leaf has an empty span and text, so
concatenating leaf text reproduces the original input.

### Retaining syntax after parsing

To migrate from `RuleNode::to_owned_tree` and `OwnedRuleNode`, call
[`Parse::into_tree`] on an indexed parse. Take any diagnostics
and counters you need first. The snapshot keeps a single copy of the input
and borrows grammar names, so the grammar source must still live long enough.
Replace `interpret_region_recovering` and `RecoveryReport` with
[`Parser::parse_repetition`] and [`Parse::errors`] to resume after
bad items. Replace `ParseReport::with_recovery` with [`Parser::parse_recovering`]
to diagnose explicit fallbacks using the winning declaration. To combine
both strategies, [`Parser::parse_repetition_with`] retries skipped runs with
an editing layer and preserves the original diagnostic on partial repairs.

```rust
use arbeto::{Grammar, Span};

let grammar = Grammar::compile(
    "rule file = word*
     rule word token = [a-z]+",
).unwrap();
let snapshot = {
    let input = String::from("one ? two");
    let tree = grammar.parser().parse_repetition("file", &input, 0);
    assert_eq!(tree.errors.len(), 1);
    tree.into_tree()
};
let region = snapshot.root();
let file = region.named_children().next().unwrap();
let word = file.rule_at_offset(7).unwrap();
assert_eq!(word.text(), "two");
assert_eq!(word.span(), Span::new(6, 9));
```

Read names and labels through `cursor.element()` and match on [`SyntaxKind`].
[`SyntaxNode::walk`] includes trivia. For the former `descendants_in_span`
query, filter the walk with `span.contains_span(node.span())`.
Byte queries skip empty matches. For a zero-width selection, use
[`SyntaxNode::smallest_covering_span`] to include them.

### Limiting recovery work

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

Check [`Parse::recovery`] for work and configuration failures.
A rejected editing layer leaves the original source errors in `tree.errors`.
Inspect [`RecoveryReport::layer_error`] for the separate grammar error.
When storing a [`GrammarSourceDiagnostic`], use `GrammarSourceDiagnostic<'g>`
to retain the offending call name from [`GrammarSourceDiagnostic::reference`].

### Recovering within a rule

Use [`Parser::parse_recovering`] with an editing grammar to retain
fallbacks as error leaves in indexed syntax. Add each fallback after the
valid alternatives. The matching declaration determines whether `@recover`
applies, even when another layer adds branches to the same rule.

When migrating from `parse_syntax`'s single `error` field, check
`tree.errors.is_empty()` or use `tree.into_result()?` for strict parsing.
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

## Grammar composition

Use [`Grammar::compose`] to combine independent layers in host order.
The base comes first. Later layers take priority. Each layer can omit `extends`
or name an earlier layer it requires. All layers share a rule namespace.
Give independent helpers distinct names. Two definitions of `helper` with
`=` conflict even if both mark it `local`. The modifier controls how
calls resolve within the shared namespace.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar base
        rule value = [0-9] #digit | `nil` #nil
    end
");

let flags = parse_grammar_source(r"
    grammar flags extends base
        rule value += `yes` #yes
    end
");

let strict = parse_grammar_source(r"
    grammar strict extends base
        // Remove the named alternative inherited from base.
        rule value -= nil
    end
");

let plain = Grammar::compose(&base, []).unwrap();
let grammar = Grammar::compose(&base, [&flags, &strict]).unwrap();
assert_eq!(grammar.header().extends, Some("base"));
assert_eq!(grammar.parent().unwrap().name(), Some("flags"));
assert!(plain.parser().parse("value", "nil", 0).is_ok());
let parsed = grammar.parser().parse("value", "yes", 0).unwrap();
assert_eq!(parsed.matched().unwrap().element().alternative_name, Some("yes"));
assert!(grammar.parser().parse("value", "nil", 0).is_err());
```

For inspection, use `header().extends` to read a layer's declared dependency.
`parent()` still returns the previous composition state used by `super`.
Compiled grammar equality now includes the declared dependency.

Borrow sources to reuse them across dialects. The grammar borrows their
declarations for its lifetime and builds its own index and edited choices.
Passing sources by value still moves the declarations into the grammar.
Use the same form for the base and layers in `compose`. Each `push_layer`
accepts either form independently.

In `strict`, `super.value` sees both `base` and `flags`. Call
[`Grammar::resolve_target`] instead to follow only the declared
parent links.

### Explaining a choice

[`Grammar::explain_alternative`] returns the changes to one label
in composition order. Each change points to the original declaration and
its source span. A removed label has a history and no active branch. A label
that never existed returns `None`. The query scans the authored edits for
that label and looks up the final branch only if the label survived.

```rust
use arbeto::{AlternativeChangeKind::*, Grammar, parse_grammar_source};

let turtle = parse_grammar_source(r"
    grammar Turtle
        rule command = `forward` #forward | `wait` #wait
    end
");

let color = parse_grammar_source(r"
    grammar Color extends Turtle
        rule command += `color` #color
    end
");

let print = parse_grammar_source(r"
    grammar Print extends Turtle
        rule command -= wait
    end
");

let mut grammar = Grammar::compose(&turtle, [&color]).unwrap();
grammar.push_layer(&print).unwrap();

let wait = grammar.explain_alternative("command", "wait").unwrap();
let changes = wait.changes.iter()
    .map(|change| (change.kind, change.owner_grammar))
    .collect::<Vec<_>>();
assert_eq!(changes, [(Defined, Some("Turtle")), (Removed, Some("Print"))]);
assert!(wait.active.is_none());

let color = grammar.explain_alternative("command", "color").unwrap();
assert_eq!(color.active.unwrap().owner_grammar, Some("Color"));
assert!(grammar.explain_alternative("command", "jump").is_none());

// Undo Print. Color stays in place and wait is available again.
assert!(grammar.pop_layer());
let wait = grammar.explain_alternative("command", "wait").unwrap();
assert_eq!(wait.active.unwrap().owner_grammar, Some("Turtle"));
assert_eq!(wait.changes.len(), 1);
```

A whole-rule replacement (`:=`) can remove labels or supply new bodies
for existing ones. Inspect [`AlternativeChange::rule`] to distinguish a
replacement from an explicit subtraction. Use [`Grammar::named_alternatives`]
for the active labels in matching order.

### Changing the stack

Use [`Grammar::push_layer`] to try a new dialect on an existing
grammar. It builds and checks one new effective rule table. A failed push
leaves the grammar unchanged. [`Grammar::pop_layer`] restores the
previous table without recompiling. At the base it returns `false`.

To change an earlier layer, pop back to the last unchanged layer and push
the revised sources in order. Borrow the parsed sources you want to reuse.
[`Grammar::compose`] remains the one-call option for a fixed stack.

### Inheritance and effective rules

Grammars can extend another grammar with `grammar Child extends Parent`. Child
rules may introduce new rules (`=`), explicitly override an ancestor rule
(`:=`), prepend alternatives to an inherited choice (`+=`), or remove
alternatives by label (`-=`). Each branch keeps the scope of the grammar
that contributed it.

```text
grammar expressions
rule expr = expr `+` [0-9] #sum | expr `-` [0-9] #difference | [0-9] #digit
end

grammar digits extends expressions
rule expr -= sum | difference
end
```

The right side of `-=` lists labels without the `#`. Unlabeled alternatives
and the relative order of surviving branches are preserved. Strict compilation
rejects missing or repeated labels and edits that leave no alternatives.
Another layer can reuse a removed label. For a parameterized rule, repeat
its parameter list on the edit. Write `rule a- = b` with a space if
the rule name ends in a hyphen. The compact form `rule a-=b` subtracts
the label `b` from `a`.

Selectors never call rules. Without an inherited target, compilation
reports `unknown-super-rule`.

[`Grammar::resolve_stack`] and [`Grammar::resolve_target`]
resolve a set of [`ParsedGrammarSource`] values by header name and `extends`
clauses, checking for missing parents, inheritance cycles, duplicate names,
invalid edit targets, unresolved references and argument counts.

### Dispatch and migration

Ordinary rule references and parameterized calls use the composed grammar.
A name must still exist in the layer that references it or an ancestor.
A formal parameter shadows rule names and evaluates its argument in the
caller's scope.

```text
grammar base
rule program = expr+
rule expr = digit | `(` expr `)`
rule digit local = [0-9]
end

grammar dialect extends base
rule expr += `yes`
rule digit := [a-f]
end
```

Parsing `program` in the dialect accepts `(yes) 2`. Calls to `digit` in the
base grammar keep their original definition because the helper is `local`.
Calling `digit` directly in the dialect selects its new definition.

- Inherited calls now see overrides by default. Mark a helper `local`
  to preserve lexical binding. In Rust, [`SourceAuthoredRule::local`]
  defaults to `false`.
- Use `=` for new rules and `:=` to replace an inherited rule. Strict
  compilation reports `implicit-override` for accidental replacements.
  Keep the parameter count of the inherited rule.
- `+=` now builds a single ordered choice. Read the matched label on the
  rule itself, including for inherited alternatives. New and inherited
  branches share a cut boundary. Use `rule expr := extra | super.expr`
  when you want a separate parent node.
- After `+=` or `-=`, the effective rule's [`SourceAuthoredRule::action`] is
  `None`. Use `node.action(&grammar)` to get the winning action even on an
  unlabeled branch. When migrating pattern matches, write
  `SyntaxKind::Rule { name }`. Declaration IDs replace `action_layer`.
- `name*` now follows the same binding precedence as `name`. Rename a
  colliding binding if you meant to collect every child of a rule.
  Hosts matching action terms directly should handle
  [`GrammarActionTerm::CaptureAllByName`]. Give each action argument and
  record field a unique name. Duplicate names produce `invalid-action`.
- `super.name` selects the previous definition relative to the layer that
  wrote the reference. Calls inside that definition follow the same dispatch
  rules as any other body.

### Extending a left-recursive rule

Only recursive alternatives **before** the first successful base case
can grow it. Given ``expr = expr `+` digit | digit``, prepending `[x]` to
`expr` makes `x` match immediately and leaves `+1` unmatched in `x+1`.
To extend the operands, give them a separate rule.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar arithmetic
    rule expr = expr `+` atom #sum | atom
    rule atom = [0-9] #number
");

let variables = parse_grammar_source(r"
    grammar variables extends arithmetic
    // Add a new operand without changing the recursive choice.
    rule atom += [x] #variable
");

let grammar = Grammar::compose(base, [variables]).unwrap();
let parsed = grammar.parser().parse("expr", "x+1", 0).unwrap();
assert_eq!(parsed.matched().unwrap().element().alternative_name, Some("sum"));
```

A labeled group grows inside its own choice before the outer choice grows.
For ``expr = (expr `+` digit | digit) #sum`` extended with
``expr += expr `*` digit #product``, `1+2*3` matches. In `1*2+3` the product
has already grown, so the group cannot resume to consume `+3`.

### Following a rule through overrides

[`RuleId`](crate::RuleId) identifies a slot. [`DeclarationId`](crate::DeclarationId)
identifies one definition or edit in the stack. Adding a dialect preserves the
slots of inherited names, even when their implementations change.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source("
    grammar base
    rule digit = [0-9]
    end
");
let mut grammar = Grammar::compose(base, []).unwrap();
let digit = grammar.effective_rule("digit").unwrap();
let (slot, original) = (digit.id, digit.declaration_id);

grammar.push_layer(parse_grammar_source("
    grammar hex extends base
    rule digit := [0-9A-F]
    end
")).unwrap();

let hex = grammar.effective_rule_by_id(slot).unwrap();
assert_ne!(hex.declaration_id, original);
assert_eq!(grammar.declaration(original).unwrap().name, "digit");
```

IDs are local to a stack. Reacquire IDs for layers you pop and replace.
When migrating code that destructures [`EffectiveRule`], include `id` and
`declaration_id` or use `..`. Obtain descriptors from the grammar instead
of constructing them with struct literals.

For an edited choice, `grammar.alternative_ids(slot)` returns each surviving
branch in matching order, including unlabeled branches. Each [`AlternativeId`]
points back to the declaration that contributed it. Its index counts from
zero in that declaration, so removing an earlier alternative leaves the ID
unchanged. Use `grammar.declaration(id.declaration)` to find the original
action and source span. Labeled branches expose the same ID through
[`NamedAlternative::id`].

### Inspecting a compiled grammar

Inherited rules live in their original layer. [`Grammar::rules`]
now iterates over borrowed effective rules in base-first order. Replace
`grammar.rules().iter()` with `grammar.rules()` and use
[`Grammar::rule`] for lookup by name. [`Grammar::direct_rules`]
returns the layer's original declarations as a borrowed slice.

[`Grammar::direct_rules`] and [`Grammar::effective_rules`]
expose read-only inspection of direct vs effective rules with owning-grammar
provenance ([`EffectiveRule`], [`EffectiveRuleResolution`], [`OverriddenRule`]).

```rust
use arbeto::{
    Grammar, EffectiveRuleResolution,
    parse_grammar_source,
};

let base = parse_grammar_source(r"
    grammar base
        rule expr = number | ident
        rule number = [0-9]+
        rule ident = [a-z]+
    end
");

let extended = parse_grammar_source(r"
    grammar hex_ext extends base
        rule expr += hex
        rule hex raw = `0` [x] [0-9a-fA-F]+
    end
");

let compiled = Grammar::resolve_target(&[base, extended], "hex_ext")
    .expect("inheritance stack resolves cleanly");

assert!(compiled.parser().parse("expr", "0xFF", 0).is_ok());
assert!(compiled.parser().parse("expr", "42", 0).is_ok());

let expr = compiled.effective_rule("expr").expect("expr effective rule");
assert_eq!(expr.resolution, EffectiveRuleResolution::Override);
assert_eq!(expr.owner_grammar, Some("hex_ext"));
assert_eq!(
    expr.overridden.map(|rule| rule.owner_grammar),
    Some(Some("base"))
);

let number = compiled.effective_rule("number").expect("number effective rule");
assert_eq!(number.resolution, EffectiveRuleResolution::Inherited);
assert_eq!(number.owner_grammar, Some("base"));

let hex = compiled.effective_rule("hex").expect("hex effective rule");
assert_eq!(hex.resolution, EffectiveRuleResolution::Direct);
assert_eq!(hex.owner_grammar, Some("hex_ext"));
```

## Caller-Owned Policy

Hosts can supply reserved words to exclude from identifier matches.

```rust
use arbeto::{
    ExpectedFragment, Span, Grammar, parse_grammar_source,
};

let mut names = parse_grammar_source(r"
    grammar names
        rule name = [A-Za-z]+
    end
");

names.rules = names.rules.into_iter()
    .map(|rule| rule.with_excluded_text(vec!["define"]))
    .collect::<Vec<_>>();

let error = Grammar::from_source(names).unwrap().parser().parse("name", "define", 10)
    .expect_err("caller excluded this word");

assert_eq!(error.span, Span::new(10, 16));
assert_eq!(error.expected, vec![ExpectedFragment::Rule("name")]);
```

## Extension Points

Use [`Grammar::parser`] to match input. Inspect [`SyntaxNode`]
subtrees and [`GrammarAction`] descriptors and interpret actions in the host.

For Interloko, that caller-owned layer lives in `interloko_compiler`: it turns
grammar actions into frontend forms, CST data, diagnostics, and MOP/EOP
projection records. Another caller could attach a formatter, analyzer,
documentation generator, or different language frontend to the same neutral
parse-tree and action-descriptor data.

## Current Limits

- Grammar source parsing is intentionally small and line-oriented.
- Semantic actions are not executed here.
- There is no package loader or import system.
- Direct left recursion is supported; indirect left-recursive cycles are not.
- Partial parse reports are inspection reports, not parser recovery.
- Diagnostics are structural spans and expected fragments, not localized prose.
- Packrat memoization is per parse and in-memory only; there is no persistent
  parser cache across calls.

[`Grammar`]: crate::Grammar
[`Grammar::direct_rules`]: crate::Grammar::direct_rules
[`Grammar::effective_rules`]: crate::Grammar::effective_rules
[`Grammar::resolve_stack`]: crate::Grammar::resolve_stack
[`Grammar::resolve_target`]: crate::Grammar::resolve_target
[`Grammar::with_trivia_policy`]: crate::Grammar::with_trivia_policy
[`EffectiveRule`]: crate::EffectiveRule
[`EffectiveRuleResolution`]: crate::EffectiveRuleResolution
[`GrammarAction`]: crate::GrammarAction
[`OverriddenRule`]: crate::OverriddenRule
[`ParseError`]: crate::ParseError
[`ParseMetrics`]: crate::ParseMetrics
[`ParsedGrammarSource`]: crate::ParsedGrammarSource
[`RuleExpression`]: crate::RuleExpression
[`SyntaxRole`]: crate::SyntaxRole
[`SourceAuthoredRule`]: crate::SourceAuthoredRule
[`SourceAuthoredRule::with_excluded_text`]: crate::SourceAuthoredRule::with_excluded_text
[`Span`]: crate::Span
[`TRIVIA_RULE_NAME`]: crate::TRIVIA_RULE_NAME
[`TransformOutput`]: crate::TransformOutput
[`TriviaPolicy`]: crate::TriviaPolicy
[`TriviaPolicy::Default`]: crate::TriviaPolicy::Default
[`parse_grammar_source`]: crate::parse_grammar_source
