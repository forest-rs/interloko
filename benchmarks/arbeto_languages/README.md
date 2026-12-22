# Turtle editor benchmark

From the workspace root run

```sh
sh benchmarks/arbeto_languages/run.sh
```

The driver builds 100, 1,000 and 10,000 copies of a 26-byte Turtle record.
It formats the middle statement at width 22. Each selection produces the
same eleven whitespace edits, including breaks inside a nested list.
Both grammars and the formatting and highlighting selectors are prepared
before measurement.

- **Fresh parse** includes recovery parsing the file, building the selection
  index and formatting one statement. **Index only** starts with that tree.
- **Retained selection** includes binary search, layout, a strict parse of
  changed output, checks for syntax equivalence and stability, and generating
  edits. Mapping one cursor and copying the entire file are separate rows.
- **Highlight retained region** finds an independent region and visits its
  scopes without printing or parsing.
- **Format + apply region + undo** starts with an Arbeto document, locates
  the region, formats it, applies the edits to a local string, maps a cursor,
  replaces that region and restores it. Length changes relocate subsequent
  regions. The driver checks the result against formatting the retained tree.

The generator knows each record's boundaries. General Turtle hosts must
establish safe boundaries before using the region path. Neither benchmark
includes a GUI or the cost of discovering new boundaries after arbitrary edits.

Allocation counts use a separate build with `stats_alloc`. Bytes measure
cumulative allocation traffic. The timing build warms up
once, then prints the median and range of seven runs. Each row reports
totals for the indicated batch size.
