# Arbeto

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
use arbeto::{Span, interpret_region, parse_grammar_source};

let grammar = r"
    grammar records
        rule field = name `:` type-name
        rule name = [A-Za-z_]+
        rule type-name = `<` name `>`
    end
";

let rules = parse_grammar_source(grammar);
let parse = interpret_region(&rules, "field", "radius: <integer>", 100)
    .expect("field should parse");

assert_eq!(parse.root.name(), Some("field"));
assert_eq!(parse.root.span, Span::new(100, 117));
assert_eq!(parse.root.text, "radius: <integer>");
assert!(parse.root.children.iter().any(|node| node.is_rule("name")));
```

### Parsing multiple regions

For a file of independent records, create one [`Parser`](crate::Parser) with
[`CompiledGrammar::parser`]. Each record gets fresh matching state and its
own byte offset. The parser reuses its allocation capacity. Returned trees
can stay live while you parse later records.

```rust
use arbeto::{CompiledGrammar, parse_grammar_source};

let grammar = CompiledGrammar::compile(parse_grammar_source(
    "rule item = name `;`
     rule name token = [a-z]+",
));
let mut parser = grammar.parser();
let file = "oak;pine;";
let first = parser.parse("item", &file[..4], 0).into_result().unwrap();
let second = parser.parse("item", &file[4..], 4).into_result().unwrap();
assert_eq!(first.root.span.end, second.root.span.start);
```

For repeated calls, use `parser.parse` for rule matches, `parser.parse_syntax`
for an indexed tree including trivia, or `parser.visit_lossless` to drive an
external builder. Drop the parser or call `parser.release_storage()` to
release its buffers after a large input.

### Migrating lossless parsers

The indexed tree replaces the recursive lossless builder. Use
`parser.parse_syntax(rule, source, offset)` in place of `parse_lossless`
or `inspect_region_lossless`. For the strict behavior of
`interpret_region_lossless`, append `.into_result()?`. A failed inspection
still preserves all bytes and any matched prefix.

Read `tree.root()` instead of the old region field. Cursors are copied by
value. Use `children()` for all children, `named_children()` for retained
rules and tokens, and `element()` for bindings, labels and branch origins.
Use `parse_recovering` with an editing grammar for explicit error leaves.
Keep the input alive with the tree or send events to your own storage.
Ordinary `parser.parse` still returns a rule tree without trivia.

## Concepts

Matching uses recursive descent with packrat memoization. Recursive expression
dispatch keeps operation-specific stack frames separate so ordinary nested input
fits host thread stacks in debug builds. Supported direct left recursion uses
seed-and-grow matching. Write the recursive alternatives before the base case,
as in ``expr = expr `+` term | term``.
An earlier successful base case takes priority over later recursive alternatives.
Cuts apply during both seeding and growth. Inert transforms can wrap the
choice or its alternatives without changing matching.

An ordinary rule cycle revisiting the same grammar scope,
rule and input position fails that path; a surrounding choice may still match a
noncyclic alternative. This does not add indirect-left-recursion support or an
unbounded-depth guarantee.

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
- **Parse tree**: a [`RuleNode`] tree returned by [`interpret_region`].
- **Node role**: [`RuleNodeRole`] classification that separates named grammar
  rules from anonymous literal, character-class, and opaque-region nodes.
- **Rule annotation**: inert [`RuleAnnotation`] metadata attached to a rule
  header with `@name` or `@name=value`.
- **Action descriptor**: inert [`GrammarAction`] data attached with
  `=> action(...)`; this crate parses it but does not execute it.
- **Caller policy**: language-specific behavior, such as reserved words, supplied
  by the caller through [`SourceAuthoredRule::with_excluded_text`] rather than
  built into this crate.

## Grammar Source

Use [`parse_grammar_source_with_diagnostics`] or [`parse_grammar_source_full`]
to report rejected declarations. The convenience [`parse_grammar_source`]
keeps only the accepted rules. When migrating existing grammars, check for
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
use arbeto::{CompiledGrammar, parse_grammar_source};

let grammar = CompiledGrammar::compile(parse_grammar_source(
    "grammar expressions
     rule line = sum `;`
     rule sum collapse = atom (`+` atom)*
     rule atom inline = word | number
     rule word raw token = [a-z]+
     rule number raw token = [0-9]+
     end",
));
let mut parser = grammar.parser();
let simple = parser.parse_syntax("line", "foo;", 0).into_result().unwrap();
assert!(simple.root().find_rule("sum").is_none());
assert_eq!(simple.root().find_rule("word").unwrap().text(), "foo");

let text = "foo + 1;";
let parsed = parser.parse_syntax("line", text, 0).into_result().unwrap();
assert_eq!(parsed.root().find_rule("sum").unwrap().text(), "foo + 1");
assert_eq!(parsed.root().leaves().map(|n| n.text()).collect::<String>(), text);
```

- `inline` passes the matched children through in source order. A binding on
  the call applies to each child, as it does for a grouped expression.
- `collapse` reuses a single unbound child if it covers the entire match.
  Operators, delimiters and additional children keep the branch visible.
- `token` emits one [named leaf](RuleNodeKind::Token). It keeps its spelling,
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

The same rule-header position also accepts inert annotations. Annotations are
preserved on [`SourceAuthoredRule`] for callers and tools, but the grammar
kernel does not interpret them while matching.

```text
grammar records
rule record-field @role=record-field @recovery-sync = name `:` type-name
end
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

For `1+2`, the root's [`RuleNode::alternative_name`] is `Some("add")`.
The child captured as `lhs` has label `atom`. A label identifies a branch
even when it matches no children. It never introduces a capture. Owned
trees preserve the label too.

Use [`CompiledGrammar::named_alternatives`] to inspect labels in priority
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
Use [`GrammarAction::argument`] for literal values and [`RuleNode::captures`]
to read the direct children selected by a named argument. Argument order
doesn't matter.

```rust
use arbeto::{
    CompiledGrammar, GrammarActionTerm, interpret_region_compiled,
    parse_grammar_source_full,
};

let source = parse_grammar_source_full(r"
    grammar example
        // Each repetition captures one keyword in source order.
        rule send = (part:keyword word)+ => send(public: true, selector: part*)
        rule keyword = [a-z]+ `:`
        rule word = [a-z]+
    end
");

let grammar = CompiledGrammar::compose(source, []).unwrap();
let node = interpret_region_compiled(&grammar, "send", "at: i put: value", 0)
    .unwrap()
    .root;
let action = node.action(&grammar).unwrap();
assert_eq!(action.argument("public"), Some(&GrammarActionTerm::Bool(true)));
let parts = node.captures(action, "selector").unwrap();
assert_eq!(parts.map(|part| part.text).collect::<String>(), "at:put:");
```

### Resolving the matched action

Use [`RuleNode::action`] with the compiled grammar that produced the
tree. The host interprets the action after matching, so backtracking
cannot run a discarded branch's effects.

```rust
use arbeto::{CompiledGrammar, interpret_region_compiled, parse_grammar_source_full};

let base = parse_grammar_source_full(r"
    grammar base
        rule value = [0-9]+ => integer()
    end
");

let words = parse_grammar_source_full(r"
    grammar words extends base
        rule value += [a-z]+ => word()
    end
");

let grammar = CompiledGrammar::compose(base, [words]).unwrap();
for (text, expected) in [("12", "integer"), ("hello", "word")] {
    let node = interpret_region_compiled(&grammar, "value", text, 0).unwrap().root;
    assert_eq!(node.action(&grammar).unwrap().name, expected);
}
```

For retained syntax, pass the same grammar stack to [`SyntaxCursor::action`].
The cursor resolves the declaration that contributed the winning branch.

## Parse Tree Inspection

[`RuleNode`] has small traversal and query helpers so callers can inspect parse
trees without parsing presentation labels such as `literal::` or `class:A-Z`.

```rust
use arbeto::{
    RuleNodeRole, Span, interpret_region, parse_grammar_source,
};

let rules = parse_grammar_source(r"
    grammar fields
        rule field = name `:` type-name
        rule name = [A-Za-z_]+
        rule type-name = `<` name `>`
    end
");

let parse = interpret_region(&rules, "field", "radius: <integer>", 100)
    .expect("field should parse");

assert_eq!(parse.root.role(), RuleNodeRole::NamedRule);
assert_eq!(parse.root.find_rules("name").len(), 2);

let colon = parse.root
    .find_by_role(RuleNodeRole::Literal)
    .into_iter()
    .find(|node| node.literal() == Some(":"))
    .expect("literal colon");
assert_eq!(colon.text, ":");

let integer = parse.root
    .smallest_covering_span(Span::new(109, 116))
    .expect("node covering integer");
assert_eq!(integer.name(), Some("name"));
assert_eq!(integer.text, "integer");
```

## Parse Errors

Failures return a [`ParseError`] with a [`Span`] and a list of expected
fragments. The span points at the unexpected source fragment when one exists,
or at a zero-width expectation point at EOF. It uses the `source_offset`
supplied to [`interpret_region`], so callers can parse embedded regions while
preserving coordinates in the larger source file.

```rust
use arbeto::{
    ExpectedFragment, Span, interpret_region, parse_grammar_source,
};

let rules = parse_grammar_source(r"
    grammar digits
        rule digits = [0-9]+
    end
");

let error = interpret_region(&rules, "digits", "", 30)
    .expect_err("empty source is not digits");

assert_eq!(error.span, Span::new(30, 30));
assert_eq!(error.expected, vec![ExpectedFragment::CharacterClass("0-9")]);
```

For tooling, [`inspect_region`] preserves a partial root when the root rule
matched but complete-region parsing failed on trailing input:

```rust
use arbeto::{Span, inspect_region, parse_grammar_source};

let rules = parse_grammar_source(r"
    grammar one
        rule root = `ok`
    end
");

let report = inspect_region(&rules, "root", "ok nope", 5);

assert!(!report.is_success());
assert_eq!(report.root.as_ref().map(|root| root.text), Some("ok"));
assert_eq!(report.error.as_ref().map(|error| error.span), Some(Span::new(8, 12)));
```

`inspect_region` and recovering parse reports also expose [`ParseMetrics`].
The counters show memo hits, misses and entries compared during lookups.
Each lookup searches only the entries for one input position. A memo hit
shares the recorded match. If the root fails, the parser repeats the match
to collect expectations. Work counters include both passes, and
`memo_entries` describes the final table.

```rust
use arbeto::{inspect_region, parse_grammar_source};

let rules = parse_grammar_source(r"
    grammar tiny
        // Both alternatives request item at the same input byte.
        rule root = item `x` | item `y`
        rule item = [a]
    end
");

let report = inspect_region(&rules, "root", "ay", 0);

assert!(report.is_success());
assert_eq!(report.metrics.memo_hits, 1);
```

## Configurable Trivia

By default, non-`raw` rules skip whitespace and `//` line comments
([`TriviaPolicy::Default`]). A grammar can customize trivia skipping by
defining a rule named `trivia` ([`TRIVIA_RULE_NAME`]), or by setting an
explicit [`TriviaPolicy`] on [`CompiledGrammar`] via
[`CompiledGrammar::with_trivia_policy`] (`TriviaPolicy::Rule("space")` for a
custom rule name, or `TriviaPolicy::None` to disable automatic skipping).

While skipping trivia, recursive trivia skipping is suspended. Ordinary
parsing omits trivia nodes. Each step requires forward progress so
nullable or cyclic trivia rules cannot loop infinitely. Child grammars inherit
their parent's trivia policy unless they declare or override `trivia`.

```rust
use arbeto::{
    CompiledGrammar, TriviaPolicy, interpret_region_compiled, parse_grammar_source,
};

let grammar = r"
    grammar hash_lang
        rule trivia raw = [\s] | `#` [^\n]*
        rule pair = name `:` name
        rule name = [A-Za-z_]+
    end
";

let compiled = CompiledGrammar::compile(parse_grammar_source(grammar));
assert_eq!(compiled.trivia_policy(), TriviaPolicy::Rule("trivia"));

let parse = interpret_region_compiled(
    &compiled,
    "pair",
    "# leading\nalpha # middle\n: beta # trailing",
    0,
)
.expect("custom # comments are skipped");
assert_eq!(parse.root.find_rules("name").len(), 2);
assert!(parse.root.find_rules("trivia").is_empty());

// Default `//` comments are no longer treated as trivia.
assert!(interpret_region_compiled(&compiled, "pair", "// nope\nalpha: beta", 0).is_err());
```

### Lossless syntax trees

[`Parser::parse_syntax`] retains the region in one indexed tree. Each
retained rule, token and grammar-defined trivia match carries its
[`SyntaxElement::origin`], even on an unlabeled branch without an action.
Resolve that ID against the same grammar stack. For code constructing
`SyntaxElement` values directly, supply `origin: None` for synthetic elements.

```rust
use arbeto::{CompiledGrammar, parse_grammar_source};

let grammar = CompiledGrammar::compile(parse_grammar_source(
    "rule name token = [a-z]+ | [0-9]+",
));
let tree = grammar.parser().parse_syntax("name", "42", 0);
let token = tree.root().children().next().unwrap().element();
let branch = token.origin.unwrap();
assert_eq!(branch.index, 1);
assert_eq!(grammar.declaration(branch.declaration).unwrap().name, "name");
```

Hosts that own a syntax tree can use [`visit_region_lossless`].
A builder receives balanced start and
finish events plus tokens, including trivia. Events carry byte spans,
grammar metadata and the actual source spelling. Failed parses emit nothing.

```rust
use arbeto::{CompiledGrammar, SyntaxEvent, parse_grammar_source, visit_region_lossless};

let rules = parse_grammar_source(r"
    rule word = i`example`
");

let grammar = CompiledGrammar::compile(rules);
let mut text = String::new();
visit_region_lossless(&grammar, "word", " Example ", 40, |event| {
    if let SyntaxEvent::Token(token) = event {
        text.push_str(token.text);
    }
}).unwrap();
assert_eq!(text, " Example ");
```

Use [`Parser::parse_syntax`] to keep whitespace and comments. The
region wrapper contains the original rule and any leading and trailing
trivia. Interior trivia appears between children. Prefer named captures
over child indices when switching from ordinary parsing. A skipped match
has role [`RuleNodeRole::Trivia`] and carries the matched alternative label.
The default policy uses `whitespace` and `comment`. Custom grammars choose
their own labels.

```rust
use arbeto::{CompiledGrammar, RuleNodeRole, parse_grammar_source};

let rules = parse_grammar_source(r"
    rule trivia raw = [\s]+ #space | `#` [^\r\n]* #comment
    rule pair = word `+` word
    rule word = [a-z]+
");

let grammar = CompiledGrammar::compile(rules);
let source = "# π\r\nx + y  ";
let tree = grammar.parser().parse_syntax("pair", source, 20).into_result().unwrap();
let region = tree.root();
let comment = region.leaves()
    .find(|n| n.element().alternative_name == Some("comment"))
    .unwrap();
assert_eq!(comment.element().kind.role(), RuleNodeRole::Trivia);
assert_eq!(region.text_at(comment.span()), Some("# π"));
assert_eq!(region.leaves().map(|n| n.text()).collect::<String>(), source);
```

[`SyntaxCursor::text_at`] resolves a semantic object's span even if the region
starts partway through a file. [`SyntaxCursor::path_to_offset`] finds
the chain of enclosing nodes at a byte position without allocating.

### Retaining syntax after parsing

To migrate from `RuleNode::to_owned_tree` and `OwnedRuleNode`, call
[`SyntaxTree::into_snapshot`] on an indexed parse. Take any diagnostics
and counters you need first. The snapshot keeps a single copy of the input
and borrows grammar names, so the grammar source must still live long enough.
Replace `interpret_region_recovering` and `RecoveryReport` with
[`Parser::parse_repetition`] and [`SyntaxTree::errors`] to resume after
bad items. Replace `ParseReport::with_recovery` with [`Parser::parse_recovering`]
to diagnose explicit fallbacks using the winning declaration. To combine
both strategies, [`Parser::parse_repetition_with`] retries skipped runs with
an editing layer and preserves the original diagnostic on partial repairs.

```rust
use arbeto::{CompiledGrammar, Span, parse_grammar_source};

let grammar = CompiledGrammar::compile(parse_grammar_source(
    "rule file = word*
     rule word token = [a-z]+",
));
let snapshot = {
    let input = String::from("one ? two");
    let tree = grammar.parser().parse_repetition("file", &input, 0);
    assert_eq!(tree.errors.len(), 1);
    tree.into_snapshot()
};
let region = snapshot.root();
let file = region.named_children().next().unwrap();
let word = file.rule_at_offset(7).unwrap();
assert_eq!(word.text(), "two");
assert_eq!(word.span(), Span::new(6, 9));
```

Read names and labels through `cursor.element()` and match on [`RuleNodeKind`].
[`SyntaxCursor::walk`] includes trivia. For the former `descendants_in_span`
query, filter the walk with `span.contains_span(node.span())`.
Byte queries skip empty matches. For a zero-width selection, use
[`SyntaxCursor::smallest_covering_span`] to include them.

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
use arbeto::{CompiledGrammar, parse_grammar_source_full};

let base = parse_grammar_source_full(r"
    grammar records
        rule block = `{` item* `}`
        rule item = [0-9] `;`
    end
");

let editing = parse_grammar_source_full(r"
    grammar editing extends records
        // Try a valid item first.
        rule block := `{` (item | bad)* `}`

        // Stop at the semicolon and leave the closing brace for block.
        rule bad @recover=item = [^;}]+ `;`
    end
");

let grammar = CompiledGrammar::compose(base, [editing]).unwrap();
let source = "{1; x; 3;}";
let tree = grammar.parser().parse_recovering("block", source, 0);
let block = tree.root().find_rule("block").unwrap();

assert_eq!(tree.errors.len(), 1);
assert_eq!(block.named_children().filter(|n| n.is_rule("item")).count(), 2);
assert_eq!(block.leaves().map(|n| n.text()).collect::<String>(), source);
```

## Grammar composition

Use [`CompiledGrammar::compose`] to combine independent layers in host order.
The base comes first. Later layers take priority. Each layer can omit `extends`
or name an earlier layer it requires. All layers share a rule namespace.
Give independent helpers distinct names. Two definitions of `helper` with
`=` conflict even if both mark it `local`. The modifier controls how
calls resolve within the shared namespace.

```rust
use arbeto::{CompiledGrammar, interpret_region_compiled, parse_grammar_source_full};

let base = parse_grammar_source_full(r"
    grammar base
        rule value = [0-9] #digit | `nil` #nil
    end
");

let flags = parse_grammar_source_full(r"
    grammar flags extends base
        rule value += `yes` #yes
    end
");

let strict = parse_grammar_source_full(r"
    grammar strict extends base
        // Remove the named alternative inherited from base.
        rule value -= nil
    end
");

let plain = CompiledGrammar::compose(&base, []).unwrap();
let grammar = CompiledGrammar::compose(&base, [&flags, &strict]).unwrap();
assert_eq!(grammar.header().extends, Some("base"));
assert_eq!(grammar.parent().unwrap().name(), Some("flags"));
assert!(interpret_region_compiled(&plain, "value", "nil", 0).is_ok());
let parsed = interpret_region_compiled(&grammar, "value", "yes", 0).unwrap();
assert_eq!(parsed.root.alternative_name, Some("yes"));
assert!(interpret_region_compiled(&grammar, "value", "nil", 0).is_err());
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
[`CompiledGrammar::resolve_target`] instead to follow only the declared
parent links.

### Explaining a choice

[`CompiledGrammar::explain_alternative`] returns the changes to one label
in composition order. Each change points to the original declaration and
its source span. A removed label has a history and no active branch. A label
that never existed returns `None`. The query scans the authored edits for
that label and looks up the final branch only if the label survived.

```rust
use arbeto::{AlternativeChangeKind::*, CompiledGrammar, parse_grammar_source_full};

let turtle = parse_grammar_source_full(r"
    grammar Turtle
        rule command = `forward` #forward | `wait` #wait
    end
");

let color = parse_grammar_source_full(r"
    grammar Color extends Turtle
        rule command += `color` #color
    end
");

let print = parse_grammar_source_full(r"
    grammar Print extends Turtle
        rule command -= wait
    end
");

let mut grammar = CompiledGrammar::compose(&turtle, [&color]).unwrap();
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
replacement from an explicit subtraction. Use [`CompiledGrammar::named_alternatives`]
for the active labels in matching order.

### Changing the stack

Use [`CompiledGrammar::push_layer`] to try a new dialect on an existing
grammar. It builds and checks one new effective rule table. A failed push
leaves the grammar unchanged. [`CompiledGrammar::pop_layer`] restores the
previous table without recompiling. At the base it returns `false`.

To change an earlier layer, pop back to the last unchanged layer and push
the revised sources in order. Borrow the parsed sources you want to reuse.
[`CompiledGrammar::compose`] remains the one-call option for a fixed stack.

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

Selectors never call rules. Without an inherited target, unchecked
compilation keeps the declaration for inspection and gives the rule an
empty choice that cannot match. Strict compilation reports
`unknown-super-rule`.

[`CompiledGrammar::resolve_stack`] and [`CompiledGrammar::resolve_target`]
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
  `RuleNodeKind::Rule { name, .. }`
  to allow for the new `action_layer` field.
- `name*` now follows the same binding precedence as `name`. Rename a
  colliding binding if you meant to collect every child of a rule.
  Hosts matching action terms directly should handle
  [`GrammarActionTerm::CaptureAllByName`]. Give each action argument and
  record field a unique name. Duplicate names produce `invalid-action`.
- `super.name` selects the previous definition relative to the layer that
  wrote the reference. Calls inside that definition follow the same dispatch
  rules as any other body.

Use [`parse_grammar_source_with_diagnostics`] for source checks and
[`CompiledGrammar::validate`] after composition. Unchecked compilation is
available to tools inspecting incomplete grammars.

### Extending a left-recursive rule

Only recursive alternatives **before** the first successful base case
can grow it. Given ``expr = expr `+` digit | digit``, prepending `[x]` to
`expr` makes `x` match immediately and leaves `+1` unmatched in `x+1`.
To extend the operands, give them a separate rule.

```rust
use arbeto::{CompiledGrammar, interpret_region_compiled, parse_grammar_source};

let rules = parse_grammar_source(r"
    rule expr = expr `+` atom #sum | atom
    rule atom = [0-9] #number
");

let variables = parse_grammar_source(r"
    // Add a new operand without changing the recursive choice.
    rule atom += [x] #variable
");

let base = CompiledGrammar::compile(rules);
let grammar = CompiledGrammar::try_compile_with_parent(variables, &base).unwrap();
let parsed = interpret_region_compiled(&grammar, "expr", "x+1", 0).unwrap();
assert_eq!(parsed.root.alternative_name, Some("sum"));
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
use arbeto::{CompiledGrammar, parse_grammar_source_full};

let base = parse_grammar_source_full("
    grammar base
    rule digit = [0-9]
    end
");
let mut grammar = CompiledGrammar::compose(base, []).unwrap();
let digit = grammar.effective_rule("digit").unwrap();
let (slot, original) = (digit.id, digit.declaration_id);

grammar.push_layer(parse_grammar_source_full("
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

Inherited rules live in their original layer. [`CompiledGrammar::rules`]
now iterates over borrowed effective rules in base-first order. Replace
`grammar.rules().iter()` with `grammar.rules()` and use
[`CompiledGrammar::rule`] for lookup by name. [`CompiledGrammar::direct_rules`]
returns the layer's original declarations as a borrowed slice.

[`CompiledGrammar::direct_rules`] and [`CompiledGrammar::effective_rules`]
expose read-only inspection of direct vs effective rules with owning-grammar
provenance ([`EffectiveRule`], [`EffectiveRuleResolution`], [`OverriddenRule`]).

```rust
use arbeto::{
    CompiledGrammar, EffectiveRuleResolution, interpret_region_compiled,
    parse_grammar_source_full,
};

let base = parse_grammar_source_full(r"
    grammar base
        rule expr = number | ident
        rule number = [0-9]+
        rule ident = [a-z]+
    end
");

let extended = parse_grammar_source_full(r"
    grammar hex_ext extends base
        rule expr += hex
        rule hex raw = `0` [x] [0-9a-fA-F]+
    end
");

let compiled = CompiledGrammar::resolve_target(&[base, extended], "hex_ext")
    .expect("inheritance stack resolves cleanly");

assert!(interpret_region_compiled(&compiled, "expr", "0xFF", 0).is_ok());
assert!(interpret_region_compiled(&compiled, "expr", "42", 0).is_ok());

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
    ExpectedFragment, Span, interpret_region, parse_grammar_source,
};

let names = parse_grammar_source(r"
    grammar names
        rule name = [A-Za-z]+
    end
");

let rules = names.into_iter()
    .map(|rule| rule.with_excluded_text(vec!["define"]))
    .collect::<Vec<_>>();

let error = interpret_region(&rules, "name", "define", 10)
    .expect_err("caller excluded this word");

assert_eq!(error.span, Span::new(10, 16));
assert_eq!(error.expected, vec![ExpectedFragment::Rule("name")]);
```

## Extension Points

The intended extension model is:

1. Use [`parse_grammar_source`] to parse grammar source into
   [`SourceAuthoredRule`] values.
2. Use [`interpret_region`] to match input and return a [`Parse`] containing a
   [`RuleNode`] tree.
3. Use [`RuleNode::walk`], [`RuleNode::find_rules`], or
   [`RuleNode::find_by_role`] to inspect the matched tree.
4. Inspect [`RuleNode`] trees and [`GrammarAction`] descriptors.
5. Interpret actions in a caller-owned layer.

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

[`CompiledGrammar`]: crate::CompiledGrammar
[`CompiledGrammar::direct_rules`]: crate::CompiledGrammar::direct_rules
[`CompiledGrammar::effective_rules`]: crate::CompiledGrammar::effective_rules
[`CompiledGrammar::resolve_stack`]: crate::CompiledGrammar::resolve_stack
[`CompiledGrammar::resolve_target`]: crate::CompiledGrammar::resolve_target
[`CompiledGrammar::with_trivia_policy`]: crate::CompiledGrammar::with_trivia_policy
[`EffectiveRule`]: crate::EffectiveRule
[`EffectiveRuleResolution`]: crate::EffectiveRuleResolution
[`GrammarAction`]: crate::GrammarAction
[`OverriddenRule`]: crate::OverriddenRule
[`Parse`]: crate::Parse
[`ParseError`]: crate::ParseError
[`ParseMetrics`]: crate::ParseMetrics
[`ParsedGrammarSource`]: crate::ParsedGrammarSource
[`RuleExpression`]: crate::RuleExpression
[`RuleNode`]: crate::RuleNode
[`RuleNode::find_by_role`]: crate::RuleNode::find_by_role
[`RuleNode::find_rules`]: crate::RuleNode::find_rules
[`RuleNode::walk`]: crate::RuleNode::walk
[`RuleNodeRole`]: crate::RuleNodeRole
[`SourceAuthoredRule`]: crate::SourceAuthoredRule
[`SourceAuthoredRule::with_excluded_text`]: crate::SourceAuthoredRule::with_excluded_text
[`Span`]: crate::Span
[`TRIVIA_RULE_NAME`]: crate::TRIVIA_RULE_NAME
[`TransformOutput`]: crate::TransformOutput
[`TriviaPolicy`]: crate::TriviaPolicy
[`TriviaPolicy::Default`]: crate::TriviaPolicy::Default
[`inspect_region`]: crate::inspect_region
[`interpret_region`]: crate::interpret_region
[`parse_grammar_source`]: crate::parse_grammar_source
