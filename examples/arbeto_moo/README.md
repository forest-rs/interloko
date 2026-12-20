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
