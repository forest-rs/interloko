# Arbeto

Arbeto is a Rust parser for composable grammars. Write a base language,
then add, replace or remove alternatives in a dialect. A parse tree keeps
the original text, including comments and whitespace, and records which
grammar declaration matched each rule.

```toml
[dependencies]
arbeto = "0.1"
```

Start with [your first grammar](https://docs.rs/arbeto/latest/arbeto/#write-your-first-grammar).
You can interpret a grammar at runtime or [generate a parser in a build
script](https://docs.rs/arbeto/latest/arbeto/codegen/). Both paths support
lossless trees and reduction into your own data structures.

Arbeto requires Rust 1.91 or newer and uses `no_std` with `alloc`.

[API and guides](https://docs.rs/arbeto) ·
[Smalltalk and Turtle](https://github.com/forest-rs/interloko/tree/main/examples/arbeto_languages) ·
[LambdaMOO](https://github.com/forest-rs/interloko/tree/main/examples/arbeto_moo)
