# Parse Tree Inspection

[`SyntaxNode`](crate::SyntaxNode) has small traversal and query helpers so callers can inspect parse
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

# Recover the source

Use [`root().text()`](crate::SyntaxNode::text) for the original spelling
without allocating. The region includes any leading and trailing trivia.
The matched rule can cover less. To reconstruct the source one token at
a time, walk the leaves in order, including whitespace and comments.

```rust
use arbeto::Grammar;

let grammar = Grammar::compile("rule word token = [a-z]+")?;
let source = "  oak // note\n";
let parsed = grammar.parser().parse("word", source, 0)?;
assert_eq!(parsed.matched().unwrap().text(), "oak");
assert_eq!(parsed.root().text(), source);

let text: String = parsed.root().leaves().map(|leaf| leaf.text()).collect();
assert_eq!(text, source);
# Ok::<(), Box<dyn std::error::Error>>(())
```

These operations use the text stored with the tree. To print values
built by a [reducer](crate::Reducer), supply a printer for those values.

# Lossless syntax trees

[`Parser::inspect`](crate::Parser::inspect) retains the region in one indexed tree. Each
retained rule, token and grammar-defined trivia match carries its
[`SyntaxElement::origin`](crate::SyntaxElement::origin), even on an unlabeled branch without an action.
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

Hosts that own a syntax tree can use [`Parser::visit`](crate::Parser::visit).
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

Use [`Parser::inspect`](crate::Parser::inspect) to keep whitespace and comments. The
region wrapper contains the original rule and any leading and trailing
trivia. Interior trivia appears between children. Prefer named captures
over child indices when switching from ordinary parsing. A skipped match
has role [`SyntaxRole::Trivia`](crate::SyntaxRole::Trivia) and carries the matched alternative label.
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

[`SyntaxNode::text_at`](crate::SyntaxNode::text_at) resolves a semantic object's span even if the region
starts partway through a file. [`SyntaxNode::path_to_offset`](crate::SyntaxNode::path_to_offset) finds
the chain of enclosing nodes at a byte position without allocating.

To find all recovery leaves, test `node.element().kind.role()` against
[`SyntaxRole::RecoveryError`](crate::SyntaxRole::RecoveryError). A required first item missing at EOF or
a zero-width `@recover` fallback emits [`SyntaxKind::Missing`](crate::SyntaxKind::Missing) with the
expected rule name. [`SyntaxKind::RecoveryError`](crate::SyntaxKind::RecoveryError) still marks skipped
input and failed regions. A missing leaf has an empty span and text, so
concatenating leaf text reproduces the original input.

# Retaining syntax after parsing

Use [`Parse::into_tree`](crate::Parse::into_tree) to keep the tree after dropping the input.
Take any diagnostics and counters you need first. The snapshot keeps a
single copy of the input and borrows grammar names.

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

Read names and labels through `cursor.element()` and match on [`SyntaxKind`](crate::SyntaxKind).
[`SyntaxNode::walk`](crate::SyntaxNode::walk) includes trivia. To select nodes in a range,
filter the walk with `span.contains_span(node.span())`.
Byte queries skip empty matches. For a zero-width selection, use
[`SyntaxNode::smallest_covering_span`](crate::SyntaxNode::smallest_covering_span) to include them.

## Editor queries

Use separate [`Selectors`](crate::Selectors) tables for features that
assign different roles to the same node. The names below are conventions
for the host. Only the locals helper expects a particular vocabulary.

| File | Example selection | Host operation |
| --- | --- | --- |
| Tags | `function @definition.function` and `function:name @name` | Navigate to the definition and display its captured name |
| References | `call @reference.function` and `call:callee @name` | List call sites without resolving overloads |
| Folds | `block @fold` | Fold a multi-line span |
| Indentation | `block @indent.begin` and `block:close @indent.end` | Increase indentation inside the block and restore it on the closing line |
| Text objects | `function @function.outer` and `function:body @function.inner` | Select the declaration or its body |
| Locals | `block @local.scope` | [Resolve names](crate::locals) with lexical shadowing |

The selector compiler checks the path against the grammar. Use a role
validator to catch misspelled tool roles, too. A window restricts the
matched nodes. Each match can still supply captures outside the window.

```rust
use arbeto::{Grammar, Selectors, Span};

let grammar = Grammar::compile("
    rule function = header `{` body:word `}`
    rule header = `fn` name:word
    rule word lexical token = [a-z]+
")?;
let tags = Selectors::compile(&grammar, "tags", &[("", "
    function @definition.function
    function > header:name @name
")], |role| matches!(role, "definition.function" | "name"))?;
let tree = grammar.parser().parse("function", "fn double {x}", 20)?;
let window = Span::new(31, 32);
let hit = tags.matches_in(tree.root(), window).next().unwrap();
assert_eq!(hit.capture("name").unwrap().text(), "double");
assert_eq!(hit.node.span(), Span::new(20, 33));
# Ok::<(), Box<dyn std::error::Error>>(())
```

For framed files, start with [`Document::regions_in`](crate::Document::regions_in).
Pass each region root and the same file window to
[`matches_in`](crate::Selectors::matches_in) or
[`visit_tree_in`](crate::highlight::visit_tree_in).
Use [`visit_layers`](crate::highlight::visit_layers) for nested colors,
and [`visit_injected`](crate::highlight::visit_injected) when a content
slice needs its own grammar. An opaque token has no descendants to query.
For name resolution, begin at the enclosing scope so declarations before
the viewport remain visible.
