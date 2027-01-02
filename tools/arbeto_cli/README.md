# arbeto

Inspect grammars without writing a host. From the workspace root, run
`cargo run -q -p arbeto_cli -- --help` or install the binary locally.

```sh
cargo install --locked --path tools/arbeto_cli
st=examples/arbeto_languages
arbeto check "$st/smalltalk.arbeto"
arbeto parse --root method --input "$st/select.st" "$st/smalltalk.arbeto"
```

Each command takes a base grammar followed by any layers in composition
order. For commands that read a sample, omit `--input` or pass `--input -`
to read stdin. Output goes to stdout. Ranges are half-open UTF-8 byte offsets.

## Find expensive decisions

```sh
arbeto profile --root method --input "$st/select.st" "$st/smalltalk.arbeto"
```

Start with the rules that examined the most bytes before failing.
A large `lookahead` count means successful matches probed far beyond
where they ended. Check for alternatives that share a long prefix.
The declaration ID distinguishes overrides with the same name.

The interpreter includes child probes in their parents, so byte counts
overlap. First-byte rejections skip evaluation and memo hits have their
own column. A failed sample still prints a report. Measure the generated
parser separately when tuning a compiled application.

## Explore a grammar

```sh
arbeto railroad "$st/smalltalk.arbeto" > smalltalk.html
arbeto railroad --rule block "$st/smalltalk.arbeto" > block.svg

moo=examples/arbeto_moo
echo 'for v, k in (m) endfor' | arbeto railroad --root verb \
    "$moo/numbers.arbeto" "$moo/verb.arbeto" "$moo/maps.arbeto" > loops.html
```

Open `loops.html` and follow **loop**. The `#pair` alternative comes from
the maps layer. Counts and first byte ranges come from retained syntax.
Inline or collapsed rules may have no count. If the sample fails, the HTML
shows the diagnostic path, the command writes the error to stderr and exits
with a failure status. See [arbeto_railroad](../../crates/arbeto_railroad)
for the diagram key and Rust API.

## Find sends and highlight selectors

```sh
arbeto query --root method --input "$st/select.st" \
    --selectors tools/arbeto_cli/tests/sends.arbeto "$st/smalltalk.arbeto"
arbeto highlight --root method --input "$st/select.st" \
    --selectors "$st/smalltalk/highlight.arbeto" "$st/smalltalk.arbeto"
```

In the [query](tests/sends.arbeto), `keyword-pattern @definition`
starts a group. The line `keyword-pattern:part @selector` captures every
direct child bound to `part`. The first group contains both keywords.

```text
0..40 @definition
  0..7 @selector "select:"
  18..30 @selector "thenCollect:"
```

Highlighting uses the same selector syntax to emit individual scopes.
The selector file applies to the final grammar layer.

## Generate Rust

```sh
arbeto codegen --root document examples/arbeto_codegen/json.arbeto > json.rs
```

Include the module in a crate using the same revision of Arbeto with
the `generated` feature. To regenerate automatically during builds, use
the [build script guide](../../crates/arbeto/doc/codegen.md).
