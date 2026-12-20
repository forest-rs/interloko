# LambdaMOO verbs with Arbeto

Parse a verb body, list references in source order, or inspect the entire
indexed AST. The default input is [a small broadcast verb](sample.moo).

```sh
cargo run -q -p arbeto_moo
printf 'return #42:ping();' | cargo run -q -p arbeto_moo -- --ast -
cargo run -q -p arbeto_moo -- --round-trip examples/arbeto_moo/sample.moo
cargo test -p arbeto_moo
```

The second command prints the two operands and argument list before
the call, then the enclosing statement, block and verb.

```text
n0 7..10 Object "#42"
n1 11..15 Name "ping"
n2 15..17 Arguments "()"
n3 7..17 Call n0 n1 n2
n4 0..18 Return n3
n5 0..18 Block n4
n6 0..18 Verb n5
```

[The AST](src/ast.rs) stores nodes in one vector and child IDs in
another. Every node has a kind, a byte span and a range of edges.
`ast[id]` looks up a node and `ast.children(id)` borrows its children in
source order. IDs belong to one verb. Children precede their parent,
so a forward scan can compute subtree information without recursion.
The last ID is the root.

The parser stores lossless syntax in a separate flat buffer. The AST
builder reads [`SyntaxCursor`](../../crates/arbeto/src/matcher/syntax.rs)
values and keeps only IDs and spans. The syntax tree retains the original
spelling, delimiters, whitespace and block comments. String statements such as `"note";`
remain visible in both representations. `--round-trip` writes the
syntax leaves in order. The reference report uses the AST to distinguish
`pass(@args)`, built-ins, system references, and static or computed
member names. Each span points into the original input.

[The grammar](verb.arbeto) targets classic
[LambdaMOO verb syntax](https://www.wrog.net/moo/pm1.8.3/ProgrammersManual.pdf).
Lowering also checks assignment targets, scatter rest targets and bare
`$` in subscripts. This example does no name resolution, loop scope
checking, type checking or execution.

## From a grammar match to syntax

For `return foo;` the lossless tree contains four leaves. The outer
region also retains any leading and trailing trivia.

```text
Region
  verb
    block
      return
        kw-return "return"
        trivia " "
        identifier "foo"
        literal ";"
```

The grammar marks `statement` and `atom` as `inline`. The precedence
rules use `collapse`, so `return foo + bar * baz;` adds a `sum` containing
a `product`. The `identifier` rule is a `token`, so each name keeps one
span even though the grammar recognizes its characters individually.

## Values and objects in a textdump

[Numeric tokens](numbers.arbeto) are shared by the verb grammar and
[stored values](values.arbeto). Either can be used independently. A
[format-4 database](textdump.arbeto) combines both with object metadata
and program records. Try a stored list containing an object and a string.

```sh
printf '4\n2\n1\n42\n2\nhello\n' | cargo run -q -p arbeto_moo -- --value -
```

The first column is the range of field IDs in the subtree. The second
is the byte range of the original record, including the tag and line endings.

```text
0..3 0..17 value List(2)
1..2 4..9 value Object(42)
2..3 9..17 value String("hello")
```

`--catalog` prints this index for the entire file. The [reader](src/textdump.rs)
follows counts for users, object slots, verb definitions, property names,
values, queued task variables and connections. Nested lists are read with
an explicit stack. Object metadata and properties retain their field
labels, including separate owner and permissions fields.

`--textdump` reports references by program address. A standalone verb ends
at EOF. The textdump layer replaces that boundary with a lookahead for
the dot line and uses the same verb for stored programs and queued tasks.

```text
rule program = header verb terminator
rule task-program = verb terminator
rule end-of-verb inline := &terminator
rule terminator raw = [.] newline
```

The reader bounds each record before parsing, so even an unfinished
comment stops at the record boundary. Spans use full-file byte offsets.
The supported format is the UTF-8-compatible subset of classic version 4
used by this fixture. Legacy clock entries, suspended VM frames and other
database versions are rejected. There is no Latin-1 conversion, reference
resolution or database import.

To reproduce the corpus check with the
[17 May 2004 LambdaCore snapshot](https://lambda.moo.mud.org/pub/MOO/LambdaCore-17May04.db.gz),
run from the workspace root.

```sh
db=$(mktemp -d)
curl -fsSL https://lambda.moo.mud.org/pub/MOO/LambdaCore-17May04.db.gz -o "$db/core.db.gz"
echo "f0eaa8f1154a511451fc469fc83df582a20700d772b780290f56f9273e69ea24  $db/core.db.gz" | shasum -a 256 -c -
gzip -dc "$db/core.db.gz" > "$db/core.db"
LAMBDACORE_DB="$db/core.db" cargo test -p arbeto_moo lambda_core -- --ignored --nocapture
cargo run -q -p arbeto_moo -- --textdump "$db/core.db" > "$db/references.txt"
```

The test checks field ranges through EOF, counted lists and all 1,727 program records for byte-exact round trips.
It also checks node ordering, parent counts, span containment and the
original source slice for every AST node.

## Dialect layers

Select a verb dialect explicitly. Each example builds the same indexed AST.

```sh
printf 'let prices = ["pear" -> 2]; return prices;' | cargo run -q -p arbeto_moo -- --moor --ast -
printf 'return flags[^..$] &. ~1;' | cargo run -q -p arbeto_moo -- --toaststunt --ast -
```

Both layers inherit [maps and paired iteration](maps.arbeto) on top of
the classic grammar. The [mooR layer](moor.arbeto) adds contextual
`let`, `const` and `global` declarations. The [ToastStunt layer](toaststunt.arbeto)
adds first-index `^` and bitwise operators with their own precedence.
These are focused subsets of the [mooR](https://github.com/rdaum/moor)
and [ToastStunt](https://github.com/lisdude/toaststunt/blob/master/src/parser.y)
languages. The database reader targets classic format 4 only.

See the [frontend benchmark](../../benchmarks/arbeto_moo) for comparisons
using the same verb bodies with mooR, Arbeto and a Rowan output adapter.

## Editing incomplete verbs

```sh
printf 'if (ready) x = ; player:tell(1); endif' | cargo run -q -p arbeto_moo -- --recover -
```

The [editing layer](recover.arbeto) recognizes damaged statements
inside nested blocks. It respects strings, comments and block boundaries.
The report prints source spans for statements and error leaves, then
exits with a failure status if diagnostics were found. Normal parsing
and AST construction still require valid syntax.
