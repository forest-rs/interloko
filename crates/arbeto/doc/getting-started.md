Arbeto parses text with a grammar you can extend. Compile the grammar
once, choose an entry rule for each input, and keep the source text and
byte spans alongside the result. For a fixed language you can also
generate Rust at build time. See the [guides](#guides) for the full
grammar syntax, parser outputs and editor support.

```toml
[dependencies]
arbeto = "0.1"
```

## Write your first grammar

Suppose a settings file contains lines like `timeout = 30`. Give each
side of the assignment a name so the Rust code can read it without
counting punctuation or spaces. This example runs with the default
features and needs no build script.

```rust
use arbeto::{Grammar, Span};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let grammar = Grammar::compile(r"
        rule setting = key:name `=` value:number
        rule name token = [a-z]+
        rule number token = [0-9]+
    ")?;
    let mut parser = grammar.parser();

    let line = "timeout = 30 // seconds";
    let parsed = parser.parse("setting", line, 0)?;
    let setting = parsed.matched().unwrap();
    let key = setting.child_by_binding("key").unwrap();
    let value = setting.child_by_binding("value").unwrap();

    let seconds = value.text().parse::<u32>()?;
    assert_eq!(key.text(), "timeout");
    assert_eq!(seconds, 30);
    assert_eq!(value.span(), Span::new(10, 12));
    assert_eq!(parsed.root().text(), line);

    // Reuse the parser for a line starting at byte 40 in the same file.
    let error = parser.parse("setting", "delay = ?", 40).unwrap_err();
    assert_eq!(error.span, Span::new(48, 49));
    Ok(())
}
```

Read the first rule from left to right. `key:name` calls `name` and binds
the result to `key`. Backticks match literal text. The `+` takes one or
more characters from a class, and `token` keeps the whole match as one leaf.
Both bindings are required here, so a successful match has both children.
For an optional binding, handle `None` instead.

[`Parser::parse`] checks the whole input. By default, Arbeto skips spaces,
newlines and `//` comments between tokens. [`Parse::matched`] gives you
the setting itself. [`Parse::root`] also covers the trailing comment.
Spans include the supplied base offset. The end byte is exclusive.
Use [`Parser::explain`] to see which rules expected something else.

## Add a dialect

Now one device allows `timeout = auto`. Give the value its own rule and
label the alternatives. The dialect adds a spelling without duplicating
the assignment rule. Rust decides what each spelling means.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar settings
        rule setting = name `=` value
        rule name token = [a-z]+
        rule value = [0-9]+ #seconds
    end
");
let device = parse_grammar_source(r"
    grammar device extends settings
        rule value += `auto` #automatic
    end
");

let mut grammar = Grammar::from_source(base)?;
assert!(grammar.parser().parse("setting", "timeout = auto", 0).is_err());

grammar.push_layer(device)?;
let mut parser = grammar.parser();
for (line, expected) in [("timeout = auto", None), ("timeout = 15", Some(15))] {
    let parsed = parser.parse("setting", line, 0)?;
    let value = parsed.matched().unwrap().child_by_rule("value").unwrap();
    let seconds = match value.element().alternative_name {
        Some("automatic") => None,
        Some("seconds") => Some(value.text().parse::<u32>()?),
        _ => unreachable!("both alternatives have labels"),
    };
    assert_eq!(seconds, expected);
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

Use [`Grammar::compose`] to build a fixed set of layers in one call.
For a grammar in its own file, pass `include_str!("settings.arbeto")`
to [`Grammar::compile`] or [`parse_grammar_source`]. When loading files at
runtime, keep the grammar strings alive while the grammar borrows them.
Arbeto uses `no_std` with `alloc` and requires Rust 1.91 or newer.
