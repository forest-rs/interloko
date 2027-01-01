# Arbeto editor benchmarks

From the workspace root run

```sh
sh benchmarks/arbeto_languages/run.sh
```

## Smalltalk recovery

Each edit removes a closing parenthesis in the middle of one method,
then restores it. Both paths check for one diagnostic after deletion and
none after undo. The indexed path tracks the grammar’s `terminated` rule
so it can reuse complete statements on either side. Each row covers ten
edit and undo pairs with 16, 256 or 1,024 unchanged statements.

## Opening a Turtle document

Compare a generated parser loading the same framed triples with
`Document::update` on the caller and `Document::load_with` on four or
eight scoped threads. Each run starts a fresh document, checks the
last record and retains all syntax until the timer stops. The timing
includes thread creation and joining the results. Grammar compilation,
framing and destruction of the finished document are outside the timer.

## Turtle region edits

The generator supplies 1 to 50,000 independent triples separated by CRLF.
Each pair locates a number by byte range, replaces one digit with `12` and restores
it. Both edits check the final record's position and the number of parsed
bytes. Compare the front, middle and end rows to see how the cost depends
on the number of following records. The splice rows insert a triple and
its CRLF before the same positions, then remove both using only the local
window. Compare a full span walk with reading the last 40 records and
locating one damaged record at the end. The viewport begins in a gap.
Removing and restoring the first record measures a full update with a
changed region map, including the work of comparing the other records.

## Turtle formatting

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
- **UTF-16 highlight ranges** converts all selected spans in source order
  to absolute JavaScript string offsets. The driver collects the spans
  before timing, so this row measures only coordinate conversion.
- **Format + apply region + undo** starts with an Arbeto document, locates
  the region, formats it, applies the edits to a local string, maps a cursor,
  replaces that region and restores it. Length changes update the position
  index. The driver checks the result against formatting the retained tree.

The generator knows each record's boundaries. General Turtle hosts must
establish safe boundaries before using the region path. Neither benchmark
includes a GUI or the cost of discovering new boundaries after arbitrary edits.

Allocation counts use a separate build with `stats_alloc`. Bytes measure
cumulative allocation traffic. The timing build warms up
once, then prints the median and range of seven runs. Each row reports
totals for the indicated batch size.

## UTF-16 editor positions

The editor benchmark changes a non-BMP character in the first Turtle
record, then projects a diagnostic from the last record back to UTF-16.
Replacing one scalar with two changes both the byte width and the column
count. The last diagnostic must keep its editor range across edit and undo.

One batch contains 100 edit and undo pairs. It includes converting the
editor range, locating and replacing the record, maintaining the line
index, and querying the diagnostic after each change. The host keeps text
per record. Opening the file and establishing the CRLF framing happen
before measurement. The separate snapshot row builds one index from scratch.

The line index rows isolate coordinate maintenance from parsing and host
text storage. They measure building an index, looking up UTF-16 positions
across the file, replacing a single byte, and pasting 100 lines followed by
undo near the front, middle and end. The paste forces blocks to split and
merge. A separate 2,000-line paste in the middle crosses page boundaries.
Compare the same batch across file sizes to spot work proportional
to the untouched text. As with the document benchmarks, edits are warmed
and the build timer stops before teardown.
