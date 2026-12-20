# Comparing LambdaMOO frontends

Use the [LambdaCore fixture](../../examples/arbeto_moo#values-and-objects-in-a-textdump)
and a local checkout of mooR. Run from the workspace root.

```sh
MOOR=../../custodian/moor LAMBDACORE_DB="$db/core.db" benchmarks/arbeto_moo/run.sh
```

The runner creates an isolated benchmark crate. No mooR dependencies enter
the workspace. The input digest pins the program section offset. Every verb
must round-trip in both lossless trees before timing. The lowering comparison
uses only verbs accepted by both frontends. Both paths include construction
and destruction. Grammar compilation, disk reads, record framing and checking
the output are outside measurement.

The most comparable rows are the lossless syntax trees. The grammars and
tree shapes differ. The two lowering rows also do different work. mooR
resolves names and scopes and drops its syntax tree. The example retains
both trees and checks selected structural constraints.

A separate instrumented release build reports allocation and reallocation
calls and cumulative bytes requested (including growth, excluding shrinkage).
These bytes measure allocation traffic, not peak or retained memory.
The uninstrumented build warms each case and reports the median and range
of seven full-corpus passes. Compare runs on the same machine.

The events row consumes every element without retaining a tree. The Arbeto
Rowan adapter instead feeds the same events to a green tree builder. It gives
each rule a distinct kind and groups terminals by category. It validates
every tree against its input. The adapter omits action and capture metadata,
which a semantic consumer could store separately.
