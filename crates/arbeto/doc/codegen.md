
Use this when the grammar is known at build time. If your program loads
or composes grammars at runtime, use [`Grammar::parser`](crate::Grammar::parser).

## Generate a parser in a Cargo project

Use the same Arbeto version for both dependencies. The build script runs
on the host. The runtime also works on `no_std` targets with `alloc`.

```toml
[build-dependencies]
arbeto = { version = "0.1", features = ["codegen"] }

[dependencies]
arbeto = { version = "0.1", features = ["generated"] }
```

**build.rs** compiles the grammar and chooses one entry rule. A build
error identifies the first unsupported construct reachable from that rule.
See [`reduce`] for supported grammar features.

```rust,no_run
use arbeto::{Grammar, codegen};
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let grammar = Grammar::compile("
        rule vector = number number number
        rule number token = [0-9]+
    ")?;
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(dir.join("vector.rs"), codegen::reduce(&grammar, "vector")?)?;
    Ok(())
}
```

**src/main.rs** includes the generated file inside its own module. Run
`cargo run` from the project root. This example collects the three
numbers with their absolute byte spans.

```rust,ignore
use arbeto::{CollectInto, Span};

mod vector {
    include!(concat!(env!("OUT_DIR"), "/vector.rs"));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut numbers = Vec::new();
    let mut out = CollectInto::new(&mut numbers, |item| {
        (item.rule == "number").then_some((item.text, item.span))
    });
    vector::reduce("1 23 4", 20, &mut out)?;
    assert_eq!(numbers[1], ("23", Span::new(22, 24)));
    Ok(())
}
```

## Choose a generated entry point

- Use `vector::reduce(source, offset, &mut ())` to check a complete input.
  Supply a [`Reducer`](crate::Reducer) to build values instead.
- Use `vector::reduce_prefix(&mut rest, offset, &mut out)` to consume
  one nonempty match. Advance the offset by the change in `rest.len()`.
  A failed match leaves both the slice and the output unchanged.
- For repeated inputs, keep a `vector::Parser::default()` and call
  the same methods on it to reuse stack capacity.
- For a work budget, use `reduce_with_limit` or `reduce_prefix_with_limit`.
  Success returns the work spent. A [`ReduceError`](crate::ReduceError)
  distinguishes a mismatch from a work limit or cancellation.

Generate a separate module for each entry point. Keep the grammar source
available to [`Parser::explain`](crate::Parser::explain) if you want
detailed diagnostics on failure. Regenerate whenever the grammar or
Arbeto changes.
