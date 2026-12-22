# Arbeto

Arbeto is a `no_std` Rust parser for composable grammars. Write a base
language once, then add or remove alternatives in dialects. Every syntax
tree retains the original text, including comments and whitespace. Byte
spans tell you where a match occurred and declaration IDs tell you which
grammar layer supplied it.

Arbeto uses `alloc` and requires Rust 1.91 or newer.

```toml
[dependencies]
arbeto = "0.1"
```

## Add a dialect

Suppose a settings file accepts numbers and `auto`. A dialect can allow
`on` and `off` and leave the rest of the grammar alone.

```rust
use arbeto::{Grammar, Span, parse_grammar_source};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let settings = parse_grammar_source(r"
        grammar settings
            rule setting = key `=` value
            rule key token = [a-z]+
            rule value =
                [0-9]+ #number
                | `auto` #automatic
        end
    ");
    let switches = parse_grammar_source(r"
        grammar switches extends settings
            rule value += `on` #enabled | `off` #disabled
        end
    ");

    let grammar = Grammar::compose(settings, [switches])?;
    let parsed = grammar.parser().parse("setting", "lights = on", 0)?;
    let value = parsed.root().find_rule("value").unwrap();
    assert_eq!(value.element().alternative_name, Some("enabled"));
    assert_eq!(value.span(), Span::new(9, 11));
    assert_eq!(value.text(), "on");
    Ok(())
}
```

For a single grammar, use `Grammar::compile(include_str!("settings.arbeto"))?`.
Pass sources by value to let the grammar own its declarations, or by
reference to share them across dialects. Names and literals borrow the
grammar text in both cases. Compile once and reuse the parser across inputs.
Actions describe what matched. Your application decides how to interpret
them.

## Choose the result you need

- **Explore syntax** with `parse`. Use `inspect` to keep partial syntax and
  diagnostics when the input is incomplete.
- **Stream the winning match** with `visit` to feed a tree builder or a
  token consumer. A failed parse sends no events.
- **Build your own values** with `reduce`. The reducer can roll back work
  when a branch fails.
- **Keep syntax across changes** with `Document` for edits or
  `AppendSession` for a growing buffer. Both report subtree reuse.

For a fixed grammar, the optional `codegen` feature can generate
Rust for one root rule in your build script. Enable `generated` on the
target dependency. Use `parse` for a lossless tree or `reduce` with the
same reducer you use in the interpreter. See the
[build script and example](https://github.com/forest-rs/interloko/tree/main/examples/arbeto_codegen).

## Build language tools

Compile selectors such as `value#enabled @constant` to highlight the
winning branch. Enable the optional `format` feature for layouts,
whitespace edits and cursor mapping. The formatter checks that edits
preserve syntax and that a second pass leaves the result unchanged.

Explore the [API documentation](https://docs.rs/arbeto) and the
[Smalltalk and Turtle](https://github.com/forest-rs/interloko/tree/main/examples/arbeto_languages)
and [LambdaMOO](https://github.com/forest-rs/interloko/tree/main/examples/arbeto_moo)
examples.
