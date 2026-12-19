# Arbeto language examples

Both hosts depend only on Arbeto. Each parses the entire input before
interpreting the selected actions. Run a bundled sample from the workspace
root, append a file name, or pass `-` for standard input.

```sh
cargo run -q -p arbeto_languages -- smalltalk
cargo run -q -p arbeto_languages -- turtle
printf 'twice: x ^ x + x' | cargo run -q -p arbeto_languages -- smalltalk -
```

## Smalltalk

[The grammar](smalltalk.grammar) reads one browser-style method, starting
at its selector. For a Tonel class file extract the method header and body
first, removing the class name, `>>` and enclosing brackets.
[The host](src/smalltalk.rs) joins selector parts and reports message sends
in parse-tree order. For example, the first selector in [select.st](select.st)
is `select:thenCollect:`.

The grammar models [Smalltalk message syntax](https://mvolkmann.github.io/blog/smalltalk/10-syntax/),
including unary, binary and keyword precedence, cascades, blocks, assignments
and returns. It also accepts pragmas and dynamic arrays. It uses ASCII
identifiers and leaves name resolution, numeric range checks and execution to
a language implementation.

## RDF Turtle

[The Turtle grammar](turtle.grammar) recognizes a subset of
[RDF 1.1 Turtle](https://www.w3.org/TR/turtle/#sec-grammar).
[A second layer](sparql.grammar) adds case-insensitive `PREFIX` and `BASE`
directives using `+=`. The [host](src/turtle.rs) reads the action selected
by each match, including the original directive action after composition.

The example expands top-level comma and semicolon shorthand while retaining
source spellings. Anonymous subjects stay together to preserve blank node
identity. Try [garden.ttl](garden.ttl) for language tags, a collection and a
blank node property list.

This is a syntax example. Prefixed names use an ASCII subset. It does not
resolve IRIs or validate namespace declarations, escapes against Unicode
scalar ranges, or datatype values.
