# Grammar syntax

[`Grammar::compile`](crate::Grammar::compile) checks the source and links rule references. It
accepts named and headerless grammars. To inspect a partial grammar,
[`parse_grammar_source`](crate::parse_grammar_source) returns the header, rules and diagnostics together.
For caller-supplied rules, put them in [`ParsedGrammarSource::rules`](crate::ParsedGrammarSource::rules) and
call [`Grammar::from_source`](crate::Grammar::from_source). This checks references, parameter counts
and inheritance. A grammar can have one header before its first rule.

A rule starts with `rule`, a name and a definition operator. Use `=`
to introduce a rule. In a [dialect](crate::Grammar), `+=` prepends
alternatives, `-=` removes named alternatives and `:=` replaces a rule.
Use `super.name` to call the previous layer's definition.

Indent a continuation further than the `rule` line. A leading `|` or `=>`
can also align with `rule`. Blank lines and whole-line comments can separate
alternatives. Labels follow the branch they name.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile(r"
    grammar tiny
        rule word =
            `a` #first
            // Try this branch if the first one fails.
            | `b` #second
        rule words = word+
    end
")?;
let parsed = grammar.parser().parse("words", "a b", 0)?;
assert_eq!(parsed.matched().unwrap().named_children().count(), 2);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Write two adjacent backticks for an empty literal. This lets an
alternative succeed without consuming input.
The reader accepts up to 64 levels of nesting in expressions and action
descriptors. This bound applies only to writing a grammar. A recursive
rule can match deeper input.

Place modifiers after the rule name and before the definition operator.
Use `local` to bind a helper where its caller was defined.

## Choosing where to skip trivia

Use `lexical` for a spelling that must stay together, such as a decimal
number. Add `token` to keep it as a single named leaf.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile("
    rule total = `$` price
    rule price lexical token = [0-9]+ `.` [0-9]+
").unwrap();
let mut parser = grammar.parser();
let parsed = parser.parse("total", "$ 12.50", 0).unwrap();
assert_eq!(parsed.root().find_rule("price").unwrap().text(), "12.50");
assert!(parser.parse("total", "$ 12 .50", 0).is_err());
```

| Rule modifier | Skip on entry and after a complete root | Skip before literals in the body |
|---|---|---|
| Omitted | Yes | Yes |
| `lexical` | Yes | No |
| `raw` | No | No |

Character classes always match at the current position. Called rules keep
their own modes. For example, if `price` calls a helper to read the digits
after the dot, make that helper `raw` to reject a gap there.

The [trivia policy](#configurable-trivia) determines what gets skipped.
By default it covers whitespace and `//` comments.

## Choosing which rules appear in the tree

Use at most one shape modifier per rule. It controls the syntax that a
successful call contributes to its parent. Recognition, trivia policy and
source coordinates stay the same.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile(
    "grammar expressions
     rule line = sum `;`
     rule sum collapse = atom (`+` atom)*
     rule atom inline = word | number
     rule word lexical token = [a-z]+
     rule number lexical token = [0-9]+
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
- `token` emits one [named leaf](crate::SyntaxKind::Token). It keeps its spelling,
  span and rule metadata. Its interior is opaque, including any bindings
  and trivia. Choose the trivia mode separately.

The requested root keeps its name. A winning label, action or rule annotation
also preserves a branch that would otherwise disappear. An edit with `+=` or
`-=` inherits the shape unless the edit supplies one. A replacement with
`:=` chooses its own shape.

Event consumers receive a [`SyntaxEvent::Token`](crate::SyntaxEvent::Token) for a named token, with no surrounding
start or finish events.

## Rule documentation

Use `///` to describe a rule for readers and tools. Documentation has no
effect on parsing or tree shape. The [documentation](crate::SourceAuthoredRule::documentation)
iterator borrows one line at a time from the original declaration.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile("
    rule file = value
    /// A positive item count.
    rule value inline = count
    /// Written in decimal.
    rule count collapse = digits
    rule digits token = [1-9] [0-9]*
")?;
let value = grammar.rule("value").unwrap();
assert!(value.documentation().eq(["A positive item count."]));

let tree = grammar.parser().parse("file", "42", 0)?;
assert!(tree.root().find_rule("value").is_none());
assert!(tree.root().find_rule("count").is_none());
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Rule annotations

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

## Expressions

Arbeto tries alternatives from left to right. The first success wins,
even if a later alternative could consume more. For example, put
`` `==` `` before `` `=` ``. A later failure in the caller does not reopen
the choice. Repetition is greedy. Use parentheses to group a sequence
or choice before applying a suffix.

| Syntax | Meaning |
| --- | --- |
| `item` | Call a rule |
| `(item \| other)` | Group a choice |
| `key:item` | Bind the match to `key` |
| `list<item, sep>` | Pass expressions to a parameterized rule |
| `item #label` | Name a top-level alternative |
| `` `record` `` | Match exact text, including a prefix of a longer word |
| `` k`if` `` | Match a keyword, shorthand for `` `if` !word-char `` |
| `` i`prefix` `` | Match text ignoring ASCII case |
| `[A-Za-z_]` | Match one character |
| `` name `:` type-name `` | Match a sequence |
| `` `a` \| `b` `` | Try alternatives in order |
| `item?`, `item+`, `item*` | Match optionally, one or more times, or zero or more times |
| `&item`, `!item` | Test for a match or a mismatch without consuming input |
| `^item` | Commit to the current alternative if the item matches |
| `` until(`end`) `` | Read up to the delimiter |
| `` nest(`(`, items?, `)`) `` | Match the delimiters and body as one group for nesting limits |
| `item => emit-item(name: name)` | Attach a transform |

Literal matching is independent of trivia. A `raw` rule can match
`` `#x` [0-9a-fA-F]+ `` against `#x41`. To match a backtick itself,
use the single-character class `` [`] ``. The delimiter in `until` is exact too.

In `nest`, both delimiters must be nonempty backtick literals. The body can
be any ordinary expression. Matching and tree shape follow the same rules as
a sequence of the opener, body and closer. Generated parsers can bound the
number of simultaneously open groups with `ParseLimits::with_nesting`.
Nesting is unlimited by default.

For keywords, define `word-char` as a **raw** rule so the test checks
the very next character. Dialects can override it like any other rule.

```rust
let grammar = arbeto::Grammar::compile(r"
    rule word-char raw = [A-Za-z0-9_]
    rule word = k`if` | [a-z]+
")?;
let mut parser = grammar.parser();
assert!(parser.parse("word", "if", 0).is_ok());
assert!(parser.parse("word", "iffy", 0).is_ok());
# Ok::<(), Box<dyn std::error::Error>>(())
```

For a BASIC dialect that accepts only uppercase or lowercase keywords,
list both spellings with the same boundary. Here digits can follow a
keyword directly. A token gives both spellings one selector, `print`.

```rust
let grammar = arbeto::Grammar::compile("
    rule line = print number
    rule print lexical token = k`PRINT` | k`print`
    rule word-char raw = [A-Za-z]
    rule number lexical token = [0-9]+
")?;
let mut parser = grammar.parser();
assert!(parser.parse("line", "PRINT42", 0).is_ok());
assert!(parser.parse("line", "print 42", 0).is_ok());
assert!(parser.parse("line", "PrInT 42", 0).is_err());
# Ok::<(), Box<dyn std::error::Error>>(())
```

ASCII case-insensitive strings have no implicit word boundary. Use
`` i`if` ![A-Za-z_0-9] `` for a keyword followed by a non-identifier
character or EOF. The leaf keeps the grammar spelling in [`literal()`](crate::SyntaxKind::literal)
and the original input in [`text()`](crate::SyntaxNode::text).

Character classes support negation (`[^a-z]`), escapes
(`\\`, `\]`, `\-`, `\n`, `\r`, `\t`), and ASCII shorthand classes
(`\d`, `\D`, `\w`, `\W`, `\s`, `\S`). Use `\u{...}` with one to six hex digits
for a Unicode scalar, including either end of a range such as
`[\u{10000}-\u{EFFFF}]`. Escape the backslash to match a literal `\u{` sequence.

## Captures and parameterized rules

Use a binding such as `from:station` when the same rule plays different
roles. [`child_by_binding`](crate::SyntaxNode::child_by_binding) returns the
first direct child with that name. Use
[`children_by_binding`](crate::SyntaxNode::children_by_binding) for all
matches in source order. An optional capture can be absent.

```rust
let grammar = arbeto::Grammar::compile("
    rule route = from:station (`via` stop:station)* `to` dest:station
    rule station token = [A-Z]+
")?;
let parsed = grammar.parser().parse("route", "BOS via PVD via NHV to NYC", 0)?;
let route = parsed.matched().unwrap();
let stops: Vec<_> = route.children_by_binding("stop").map(|s| s.text()).collect();
assert_eq!(route.child_by_binding("from").unwrap().text(), "BOS");
assert_eq!(stops, ["PVD", "NHV"]);
assert_eq!(route.child_by_binding("dest").unwrap().text(), "NYC");
# Ok::<(), Box<dyn std::error::Error>>(())
```

To reuse a pattern with different elements or separators, give the rule
parameters. Arguments are grammar expressions. Keep the opening `<`
next to the rule name when calling it. The compiler checks the argument
count. Choose a rule without parameters as the parser's entry point.

```rust
let grammar = arbeto::Grammar::compile("
    rule list<item, sep> = item (sep item)*
    rule stations = list<station, `,`>
    rule version = list<number, `.`>
    rule station token = [A-Z]+
    rule number token = [0-9]+
")?;
let mut parser = grammar.parser();
let parsed = parser.parse("stations", "BOS, PVD, NYC", 0)?;
let names: Vec<_> = parsed.matched().unwrap().named_children()
    .map(|s| s.text()).collect();
assert_eq!(names, ["BOS", "PVD", "NYC"]);
assert!(parser.parse("version", "0.1.0", 0).is_ok());
assert!(parser.parse("stations", "BOS,", 0).is_err());
# Ok::<(), Box<dyn std::error::Error>>(())
```

Here `list` passes its children through to the calling rule. Bind the
element inside `list` if you need to capture just the elements. A binding
on the whole application can also pick up the separators.

## Named alternatives

Give a top-level branch a name with a trailing `#label` before the next
`|` or the rule's action. Labels are optional and local to a rule.

Construct labeled branches with [`RuleExpression::alternative`](crate::RuleExpression::alternative) in Rust.

```text
rule expr = lhs:expr `+` digit #add | digit #atom
rule digit = [0-9]
```

For `1+2`, the root's `element().alternative_name` is `Some("add")`.
The child captured as `lhs` has label `atom`. A label identifies a branch
even when it matches no children. It never introduces a capture. Owned
trees preserve the label too.

Use [`Grammar::named_alternatives`](crate::Grammar::named_alternatives) to inspect labels in priority
order, including their grammar of origin. An extension (`+=`) cannot
reuse an inherited label. Replacement (`:=`) starts a new set.

Adding a label or action to an inlined parametric branch creates a rule
node for that branch. Code that visits [`RuleExpression`](crate::RuleExpression)
directly should descend into [`RuleExpression::Alternative`](crate::RuleExpression::Alternative). Source
diagnostics report malformed or nested labels and duplicate names.

## Lookahead and cuts

Repetition binds more tightly than lookahead and cuts, so `&item*` means
`&(item*)`. Keep a prefix next to its operand, as in `&item`. A cut
commits only the innermost enclosing choice. Its effect ends at an
optional, a repetition, an outer choice, or a rule boundary.

Use a cut when a matched operator makes its operand mandatory. Without
the cut below, `1` is a valid prefix of `1-` and the parser reports
trailing input at the minus. With the cut, it asks for a number at EOF.
The interpreter and generated parser both honor the cut. Use the
interpreter’s [`explain`](crate::Parser::explain) for the expected
fragments and enclosing rules.

```rust
use arbeto::{Grammar, Span};

let grammar = Grammar::compile("
    rule expr = expr ^`-` number | number
    rule number token = [0-9]+
")?;
let failure = grammar.parser().explain("expr", "1-", 20).unwrap();
assert_eq!(failure.error.span, Span::new(22, 22));
assert_eq!(failure.context.last().unwrap().rule, "number");
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Sharing a prefix

A comparison like `atom relop atom | atom` may parse the first `atom`
twice. If an atom can contain another comparison, retries can multiply
with every pair of parentheses. Move the common call before the choice.
The presence of the `op` binding tells you which form matched.

```rust
use arbeto::{Grammar, Span};

let grammar = Grammar::compile("
    rule expr = lhs:atom (op:^relop rhs:atom | !relop)
    rule relop token = `<=` | `<`
    rule atom = number | `(` expr `)`
    rule number token = [0-9]+
")?;
let mut parser = grammar.parser();
let parsed = parser.parse("expr", "(1) <= 2", 0)?;
let expr = parsed.matched().unwrap();
assert_eq!(expr.child_by_binding("op").unwrap().text(), "<=");
assert_eq!(expr.child_by_binding("rhs").unwrap().text(), "2");

let plain = parser.parse("expr", "(1)", 0)?;
assert!(plain.matched().unwrap().child_by_binding("op").is_none());
assert_eq!(parser.parse("expr", "1<=", 0).unwrap_err().span, Span::new(3, 3));
# Ok::<(), Box<dyn std::error::Error>>(())
```

The cut commits the first arm once the operator matches. The second
arm accepts a plain atom when there is no operator. An optional suffix
would let the parser discard an incomplete comparison and report the
operator as trailing input.

## Transforms

Transforms produce [`TransformOutput`](crate::TransformOutput) and optional [`GrammarAction`](crate::GrammarAction) values.
Use [`GrammarAction::argument`](crate::GrammarAction::argument) for literal values and [`SyntaxNode::captures`](crate::SyntaxNode::captures)
to read the direct children selected by a named argument. Argument order
doesn't matter. A bare name selects a binding if one exists, otherwise
it selects a rule. Append `*` to select all matching children. Values
can also be booleans, integers, quoted strings, lists, records or nested
calls. See [`GrammarActionTerm`](crate::GrammarActionTerm) for the Rust
representation.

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

## Resolving the matched action

Use [`SyntaxNode::action`](crate::SyntaxNode::action) with the compiled grammar that produced the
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

For retained syntax, pass the same grammar stack to [`SyntaxNode::action`](crate::SyntaxNode::action).
The cursor resolves the declaration that contributed the winning branch.

# Configurable Trivia

By default, non-`raw` rules skip whitespace and `//` line comments
([`TriviaPolicy::Default`](crate::TriviaPolicy::Default)). A grammar can customize trivia skipping by
defining a rule named `trivia` ([`TRIVIA_RULE_NAME`](crate::TRIVIA_RULE_NAME)), or by setting an
explicit [`TriviaPolicy`](crate::TriviaPolicy) on [`Grammar`](crate::Grammar) via
[`Grammar::with_trivia_policy`](crate::Grammar::with_trivia_policy) (`TriviaPolicy::Rule("space")` for a
custom rule name, or `TriviaPolicy::None` to disable automatic skipping).

While skipping trivia, recursive trivia skipping is suspended. Matched
trivia appears as leaves between grammar children. Each step requires forward progress so
nullable or cyclic trivia rules cannot loop infinitely. Child grammars inherit
their parent's trivia policy unless they declare or override `trivia`.

For checked formatting, label the gaps you allow the formatter to edit
`#whitespace`. Other trivia, including comments, must keep its spelling.

```rust
use arbeto::{
    Grammar, TriviaPolicy,
};

let grammar = r"
    grammar hash_lang
        rule trivia raw = [\s]+ #whitespace | `#` [^\n]* #comment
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

## Highlight comments and directives

Each successful call to the trivia rule produces one leaf, even for
nested comments. Give whitespace, comments and directives separate
alternatives. Arbeto repeats the rule automatically. Wrapping the entire
choice in `+` would combine adjacent matches into a single leaf.

`trivia#comment` selects a branch labeled `#comment`. If there is no
such label, [`Selectors`](crate::Selectors) can also use the name of a
helper that makes up an entire unlabeled branch of the trivia rule.
This shorthand leaves [`SyntaxElement::alternative_name`](crate::SyntaxElement::alternative_name)
unchanged. Use an explicit label for a sequence or repetition.

```rust
use arbeto::{Grammar, Selectors, highlight};

let grammar = Grammar::compile(r"
    rule file = name*
    rule name token = [a-z]+
    rule trivia raw = [\s]+ #whitespace | comment | directive
    rule comment raw = `//` [^\r\n]*
    rule directive raw = `#` [^\r\n]*
")?;
let rules = Selectors::highlights(&grammar, &[("", "
    trivia#comment @comment
    trivia#directive @keyword
")])?;

let source = "#define N 1\r\n  oak // π";
let parsed = grammar.parser().parse("file", source, 0)?;
let mut spans = Vec::new();
highlight::visit_tree(parsed.root(), &rules, |item, scope| {
    spans.push((item.text, scope));
});
assert_eq!(spans, [("#define N 1", "keyword"), ("// π", "comment")]);
# Ok::<(), Box<dyn std::error::Error>>(())
```

# Caller-Owned Policy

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
