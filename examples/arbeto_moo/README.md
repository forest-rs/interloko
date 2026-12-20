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

The lossless syntax tree keeps the original spelling, delimiters,
whitespace and block comments. String statements such as `"note";`
remain visible in both representations. `--round-trip` writes the
syntax leaves in order. The reference report uses the AST to distinguish
`pass(@args)`, built-ins, system references, and static or computed
member names. Each span points into the original input.

[The grammar](verb.grammar) targets classic
[LambdaMOO verb syntax](https://www.wrog.net/moo/pm1.8.3/ProgrammersManual.pdf).
Lowering also checks assignment targets, scatter rest targets and bare
`$` in subscripts. This example does no name resolution, loop scope
checking, type checking or execution.

## Verbs embedded in a textdump

[The textdump layer](textdump.grammar) gives the inherited `verb` rule a
new context. A standalone verb ends at EOF. A stored verb ends just
before a line containing a single dot.

```text
grammar textdump extends lambdamoo
rule program = header verb terminator
rule header raw = address newline
rule address raw = [#] digits [:] digits
rule newline raw = [\r]? [\n]
rule end-of-verb := &terminator
rule terminator raw = [.] newline
end
```

[The Rust reader](src/textdump.rs) follows the counts in a format-4
LambdaMOO database to skip users, objects and property values. That keeps
a property containing `#0:1` from looking like a program. It bounds each
record before parsing, so even an unfinished comment stops at the record
boundary. The syntax tree covers the header, verb and terminator. The AST
covers the verb, using byte offsets into the full file.

`--textdump` prints references grouped by program address. The example
reads UTF-8 input (including ASCII) and ignores the task and connection
sections. It does no Latin-1 conversion or database import.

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

The test checks all 1,727 program records for byte-exact round trips.
It also checks node ordering, parent counts, span containment and the
original source slice for every AST node.

## Dialect layers

Select a verb dialect explicitly. Each example builds the same indexed AST.

```sh
printf 'let prices = ["pear" -> 2]; return prices;' | cargo run -q -p arbeto_moo -- --moor --ast -
printf 'return flags[^..$] &. ~1;' | cargo run -q -p arbeto_moo -- --toaststunt --ast -
```

Both layers inherit [maps and paired iteration](maps.grammar) on top of
the classic grammar. The [mooR layer](moor.grammar) adds contextual
`let`, `const` and `global` declarations. The [ToastStunt layer](toaststunt.grammar)
adds first-index `^` and bitwise operators with their own precedence.
These are focused subsets of the [mooR](https://github.com/rdaum/moor)
and [ToastStunt](https://github.com/lisdude/toaststunt/blob/master/src/parser.y)
languages. The database reader targets classic format 4 only.

See the [frontend benchmark](../../benchmarks/arbeto_moo) for comparisons
using the same verb bodies with mooR, Arbeto and a Rowan output adapter.
