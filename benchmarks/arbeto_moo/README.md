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

The most comparable rows are the lossless syntax trees. Before timing, the
runner counts branches and tokens in both Rowan trees and reports the
maximum branch depth, counting the root as depth one. Arbeto includes an
outer region around each verb. Both trees count trivia as tokens.

The two lowering rows also do different work. mooR resolves names and
scopes and drops its syntax tree. The example retains both trees and
checks selected structural constraints.

A separate instrumented release build reports allocation and reallocation
calls and cumulative bytes requested (including growth, excluding shrinkage).
These bytes measure allocation traffic, not peak or retained memory.
The uninstrumented build warms each case and reports the median and range
of seven full-corpus passes. Compare runs on the same machine.

The syntax, events, indexed AST and Rowan comparisons run twice. The first row creates a parser
per verb. The reused row creates a parser per corpus pass, including initial
growth and final destruction in the measurement. Each verb starts with
empty memo tables. The runner checks equality of the fresh and reused Rowan
trees before timing.

The generated syntax and indexed AST rows reuse one generated parser per
corpus pass. The driver compares every generated tree at a nonzero offset
with the interpreter before timing. Both use the same AST builder.

The syntax row builds Arbeto's flat lossless tree. Before timing, the runner
checks every byte against the original source and relocates a cursor.
The relocated tree must match a fresh parse at the target offset.
The indexed AST rows lower directly from cursors over that flat tree and retain both syntax and semantic output.

The events row consumes every element without retaining a tree. The Arbeto
Rowan adapter instead feeds the same events to a green tree builder. It gives
each retained rule and named token a distinct kind and groups anonymous
terminals by category. It validates every tree against its input. The
adapter omits action and capture metadata, which a semantic consumer
could store separately.

## Profiling the lossless parser

Use the same uncompressed database and set `LAMBDACORE_DB` before running
either command. The profile driver needs only Arbeto and the fixture.
It compiles the grammar and frames all verbs before the measured loop. Each pass builds indexed syntax with one reusable parser.

```sh
export LAMBDACORE_DB="$db/core.db"
benchmarks/arbeto_moo/run.sh sample
benchmarks/arbeto_moo/run.sh dhat
```

On macOS, `sample` attaches to the release executable for five seconds
while it repeats the corpus. The sample can include process startup.
DHAT instruments one pass, starting after setup and including destruction
of every parse tree. The output files are `sample.txt` and `dhat-heap.json`
in `CARGO_TARGET_DIR`, which defaults to `target/moo-compare`.

DHAT counts the whole new block on a reallocation. The comparison's
`stats_alloc` build counts only growth. Compare cumulative bytes within
one profiler. Use DHAT's peak live bytes for simultaneous heap usage.

## Editing a verb

```sh
LAMBDACORE_DB="$db/core.db" benchmarks/arbeto_moo/run.sh edits
```

This mode needs only the pinned file. Each verb body is an independent
input for the standalone verb grammar. The host supplies the addresses,
terminators and byte ranges. The textdump grammar instead needs the
terminator inside each program, as shown in the textdump example.

One batch applies an edit and undoes it. Both directions have already
been checked against fresh parses of every verb. Compare rebuilding two
documents with updating one retained document twice. The unchanged pair
measures validation and comparison overhead. The isolated pair parses
only the affected verb twice with a warm parser. Source construction,
host framing, grammar compilation and correctness checks are excluded.
All rows include the cost of owning each newly parsed region. Allocation
bytes measure cumulative traffic across the pair.

## Auditing rule reads after edits

With the same pinned database, run the audit without a mooR checkout.

```sh
LAMBDACORE_DB="$db/core.db" benchmarks/arbeto_moo/run.sh reads
```

For each verb, append a statement, delete the last semicolon if present,
and insert `()` after the first eligible name. Each edit starts with the
original source. The runner checks the complete traced parse against
ordinary inspection before and after each edit.

The audit pairs rule evaluations reached in both parses at the same
position up to the edit, with the same declaration and trivia context.
When the edit falls outside an earlier evaluation's examined bytes and
EOF probe, the entire read record must match. For calls starting strictly
after the edit, it compares the records after shifting every position by
the change in source length. The verb grammar has no parameterized calls.

A separate count shows how often checking only the consumed bytes would
miss a change of success or matched end. Matching read records alone
cannot establish that a syntax subtree can be reused.

The measured passes use one parser per pass over the unedited verbs.
The callback consumes each record without saving it. The checks and
comparison tables are outside the measurement.

## Reusing statements within a verb

```sh
LAMBDACORE_DB="$db/core.db" benchmarks/arbeto_moo/run.sh subtrees
```

Use the same pinned database. This comparison changes all 1,727 verbs
so that whole-region reuse cannot hide the work inside a verb. The host
supplies new spans. Each edit inserts `/* π */ ` before the first semicolon
in the second half of the verb, or appends it if there is none. Undo
restores the exact input. Both modes build a complete flat tree per verb.

The load rows construct and drop a document. The edit rows start with a
populated document and include both updates. Compare the first pair's
allocation counts with the warmed pair. Repeated edits can reuse spare
capacity in the syntax tree, source, index and scratch buffers. An edit
that outgrows a buffer can allocate again. The instrumented build also
reports live requested bytes after loading, after four edit pairs, and
after `Document::compact`. These snapshots exclude the grammar and input
files. They do not measure peak usage.

Before timing, compare every region with fresh inspection, including
bindings, alternative origins, trivia, offsets and errors. Also damage
each verb, restore it, prepend a statement and undo that change. A failed
root can skip matching work before diagnostic replay but has no winning
subtrees to copy. The reported subtree count includes only those copied
into the result.

The last two rows time **1,000 edit-and-undo pairs** on the middle verb
(`#46:4`). Insert a comment before its first semicolon, then remove it.
The snapshot path receives all spans. The byte-range path looks up the
old range with `region_for_edit` and slices the updated file for
`replace_region`. Both include shifting later records. Neither includes
building input snapshots. Check syntax, diagnostics, recovery and work
counters on both paths before timing.

## Collecting object references

```sh
LAMBDACORE_DB="$db/core.db" benchmarks/arbeto_moo/run.sh reduce
```

Compare `visit`, interpreted `reduce` and generated `reduce` on the original
verbs in concatenated coordinates. Each pass starts with a fresh parser
and one output vector. Check the ordered object spans before timing
each implementation. The two recognition rows use an empty reducer.
Generation and grammar compilation happen outside the timed region.

A separate comparison of `visit` and interpreted `reduce` parses a single list of 100,000 object references using a rule added to
the verb grammar. Its elements only need to match `object`.

The `CollectInto` adapter truncates provisional output on backtracking. The event
visitor receives the winning syntax after recognition. Both measurements
include the returned vector's growth. The allocation rows report cumulative
requests, including growth of parser scratch space.

## Resolving layouts

```sh
LAMBDACORE_DB="$db/core.db" benchmarks/arbeto_moo/run.sh layouts
```

Build layout documents from already parsed verbs. Then resolve the same
documents at widths 40 and 80. Local commits to each choice before seeing
what follows. Optimal keeps alternatives that leave more room for later
text. Both count overflow in Unicode scalar columns. A fallback preserves
the input verb and makes no optimality claim.

The driver measures construction and resolution separately. It reports
allocation events and bytes, work charged to the search budget, cache hits,
the largest number of candidates retained for a subproblem, fallbacks and
total columns beyond the target width. Reparse and idempotence checks run
outside the timing loop.
