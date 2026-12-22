# Arbeto language examples

Both hosts use Arbeto’s [highlighting](../../crates/arbeto/src/highlight.rs) and [checked formatting](../../crates/arbeto/src/format.rs).
Each parses the entire input before
interpreting the selected actions. Run a bundled sample from the workspace
root, append a file name, or pass `-` for standard input.

```sh
cargo run -q -p arbeto_languages -- smalltalk
cargo run -q -p arbeto_languages -- turtle
printf 'twice: x ^ x + x' | cargo run -q -p arbeto_languages -- smalltalk -
```

Both hosts read indexed, lossless syntax through Arbeto cursors. A cursor
resolves actions from the winning declaration and reads captures directly
from the child bindings. Comments and whitespace remain labeled leaves. Pass `--round-trip` to rebuild the input from those
leaves after constructing the semantic objects. From the workspace root,
these comparisons should produce no output.

```sh
cargo run -q -p arbeto_languages -- smalltalk --round-trip | cmp - examples/arbeto_languages/select.st
cargo run -q -p arbeto_languages -- turtle --round-trip | cmp - examples/arbeto_languages/garden.ttl
```

## Highlighting

`--highlight` prints half-open UTF-8 byte ranges, scopes and escaped text.
The [Smalltalk selectors](smalltalk/highlight.arbeto) distinguish a method
declaration from a send, even when both spell the selector the same way.
The [Turtle selectors](turtle/highlight.arbeto) distinguish subjects and
predicates. A [SPARQL layer](sparql/highlight.arbeto) specializes directives.

```sh
printf 'size ^ self size' | cargo run -q -p arbeto_languages -- smalltalk --highlight -
printf '<x> <x> <x> .' | cargo run -q -p arbeto_languages -- turtle --highlight -
```

On damaged input the highlighter uses the editing grammar. Skipped bytes
get a single `error` span. Missing delimiters have no bytes to color.
Use `--recover` to see their insertion points and other diagnostics.

```sh
cargo run -q -p arbeto_languages -- smalltalk --highlight examples/arbeto_languages/recover.st
```

## Smalltalk

[The grammar](smalltalk.arbeto) reads one browser-style method, starting
at its selector. For a Tonel class file extract the method header and body
first, removing the class name, `>>` and enclosing brackets.
[The host](src/smalltalk.rs) joins selector parts and reports message sends
in parse-tree order. For example, the first selector in [select.st](select.st)
is `select:thenCollect:`. The grammar binds each keyword to `part`.
The same host lookup reads `selector: part*` for keyword sends and
`selector: selector` for unary and binary sends.

The [AST](src/smalltalk/ast.rs) keeps the original source and byte ranges
for selector parts, receivers, arguments and comments. A cascade shares
one receiver across its arms. For example, in `List new add: x; yourself`
both `add:` and `yourself` are sent to the result of `List new`. Literal
contents and pragmas remain source slices.

The grammar models [Smalltalk message syntax](https://mvolkmann.github.io/blog/smalltalk/10-syntax/),
including unary, binary and keyword precedence, cascades, blocks, assignments
and returns. It also accepts pragmas and dynamic arrays. It uses ASCII
identifiers and leaves name resolution, numeric range checks and execution to
a language implementation.

### Rename a selector

```sh
cargo run -q -p arbeto_languages -- smalltalk --rename select:thenCollect: filter:map:
printf 'at: i put: v ^ self at: i put: v' | cargo run -q -p arbeto_languages -- smalltalk --rename at:put: store:as: -
```

The second command prints `store: i as: v ^ self store: i as: v`.
Only the byte ranges of matching selector parts change. Comments, spaces,
line endings, argument names, strings and symbol literals stay intact.
The command prints the result to standard output and leaves files untouched.

A rename must keep the selector kind and number of arguments. It applies to
the declaration and all matching sends in this method, regardless of the
receiver's class. It does not follow dynamic dispatch or reflective uses.

### Format a method

```sh
printf 'write: s s nextPutAll: a;space;nextPut: $!' |
  cargo run -q -p arbeto_languages -- smalltalk --format --width 22 -
```

```smalltalk
write: s s
    nextPutAll: a;
    space;
    nextPut: $!
```

The [format selectors](smalltalk/format.arbeto) identify sends, cascade
arms and literals. The [Smalltalk formatter](src/smalltalk/format.rs)
spaces binary sends and keyword arguments and offers breaks before keyword
parts and cascade arms. It keeps existing line breaks, comments and literals.
Width defaults to 80 Unicode scalar values per line, counting a tab as one.
Long literals and preserved lines can exceed the target.

The shared layout engine checks that edits preserve syntax and stabilize
on a second pass. If the search exceeds its budget the method stays intact.

### Check the Pharo corpus

The [opt-in test](src/smalltalk/pharo.rs) uses `curl` to read six class
files at a [pinned Pharo 15 revision](https://github.com/pharo-project/pharo/tree/ca6890ad99ddd74af1bedb47d648ac645a0188e5/src).
Set `PHARO_SOURCE_DIR` to the revision's `src` directory for an offline run.
It adds a grammar layer for the method brackets and parses 806 methods
in place. The test checks selectors against the headers, checks borrowed
and owned spans against the original files, and compares the AST's
messages and arguments with the matched actions. It checks all 6,275 highlighted
selector parts against the AST in file coordinates. It also formats at widths
40 and 80. The test applies all [whitespace edits](../../crates/arbeto/src/format/edits.rs)
for each class file together, then reparses it and compares selectors,
argument counts and the mapped byte range of each selector part.
It does not run Pharo.

```sh
cargo test -p arbeto_languages pharo_methods -- --ignored --nocapture
```

## RDF Turtle

[The Turtle grammar](turtle.arbeto) recognizes a subset of
[RDF 1.1 Turtle](https://www.w3.org/TR/turtle/#sec-grammar).
[A second layer](sparql.arbeto) adds case-insensitive `PREFIX` and `BASE`
directives using `+=`. The [host](src/turtle.rs) reads the action selected
by each match, including the original directive action after composition.

Each expanded triple keeps byte spans for the original statement, subject,
predicate and object. For comma and semicolon shorthand, several triples
can refer to the same source terms. Anonymous subjects stay together to preserve blank node
identity. Try [garden.ttl](garden.ttl) for language tags, a collection and a
blank node property list.

The host checks prefix declarations in document order and validates
Unicode escapes in context. This example preserves source spellings.
It does not resolve IRIs, construct an RDF graph or validate datatypes.

### Format Turtle

```sh
printf '<s><p><a>,<b>,<c>;<q>[<r>1,2,3;<t>4].' |
  cargo run -q -p arbeto_languages -- turtle --format --width 22 -
```

```turtle
<s> <p> <a>,
    <b>,
    <c> ;
    <q> [
        <r> 1, 2, 3 ;
        <t> 4
    ] .
```

The [format selectors](turtle/format.arbeto) group predicates, objects,
collections and bracketed property lists. The formatter preserves directives,
RDF terms and existing line breaks. It keeps the whitespace on both sides
of a `#` comment, including the newline that ends it. Formatting checks
syntax without resolving prefixes or expanding triples.

### Format a selection

```sh
printf '<a><b>, .\n<s><p>1,2.\n<x><y>3.\n' |
  cargo run -q -p arbeto_languages -- turtle --format --range 13..13 -
```

```turtle
<a><b>, .
<s> <p> 1, 2 .
<x><y>3.
```

`--range` takes a half-open UTF-8 byte range. A caret selects the statement
containing that byte. A wider range selects every statement it touches.
The CLI parses the document with recovery once. Its [statement index](src/turtle/format.rs)
borrows the intact, enabled statements. Binary searches locate the selection.
The formatter reads each original statement directly from that tree and
strictly reparses only changed output. The damaged first statement above stays
untouched. Omit `--range` to require a complete document.

Top-level `# fmt: off` and `# fmt: on` comments suspend and resume formatting.
Each statement has its own layout budget and starts at column zero for width
measurement. Directives and gaps between statements stay intact.

Add `--edits` to print original byte ranges and escaped replacements in
source order. For example, `13..13 " "` inserts a space before `<p>`.
Apply edits in reverse order to mutate a buffer in place. The
[edit API](../../crates/arbeto/src/format/edits.rs) can also map a cursor through
the changes. At an insertion, `Before` keeps it with the preceding token
and `After` keeps it with the following token.

### Restrict a dialect

To see a host change the language while keeping the same base grammar,
run the `restrict_and_restore_directives` test. It pushes a layer containing
`rule directive -= sparql`, checks the history of that alternative and pops
the restriction. The original `@prefix` directive works throughout.

```sh
cargo test -p arbeto_languages restrict_and_restore_directives
```

### Retain syntax in an editor

The index belongs to one immutable revision. Keep it across selection
changes. After a text edit, rebuild it from the new tree. If a host already
maintains independently delimited regions with `arbeto::Document`, it can
instead use `region_for_edit` and pass a complete, unbound rule from that
region to `FormatEdits::format_node`. Only use that path when the edit
preserves the region boundaries. Arbitrary Turtle can span multiple lines.

The [editor benchmark](../../benchmarks/arbeto_languages) exercises both
paths, including highlighting, cursor mapping, replacement and undo.

## Editing incomplete input

```sh
cargo run -q -p arbeto_languages -- smalltalk --recover
printf '<s> <p> "x.y" , . <s> <p> <o> .' | cargo run -q -p arbeto_languages -- turtle --recover -
```

The [Smalltalk example](recover.st) reports three mistakes in one pass,
one in the method body, one inside a block and one inside a dynamic array.
The `price` and `flush` sends and the final return remain visible. Supply
a file or `-` to inspect another method.

The editing grammar can also report absent closing parentheses. Try

```sh
printf 'example\n self log: (x size. [ (x first ]. self flush. ^(x last' |
    cargo run -q -p arbeto_languages -- smalltalk --recover -
```

Look for three `missing close-paren` entries, just before the period,
at the closing bracket and at end of input. Each marks an insertion
point. The original punctuation and the `flush` send remain in the tree.

These examples intentionally exit with diagnostics. Each editing layer
uses the language's own rules for quoted text and other tokens that may
contain a period. The report keeps byte spans for the damaged statement
and the surrounding syntax. Semantic operations still use strict parsing.
