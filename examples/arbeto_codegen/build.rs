//! Generate one Rust module per entry point.
use arbeto::{Grammar, codegen};
use std::{env, fs, path::PathBuf};

mod languages;
mod messages;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(
        out.join("turtle.rs"),
        codegen::document(
            include_str!("../arbeto_languages/turtle.arbeto"),
            &[include_str!("../arbeto_languages/sparql.arbeto")],
            "triple-statement",
        )?,
    )?;
    let grammar = Grammar::compile(include_str!("facet.arbeto"))?;
    fs::write(out.join("facet.rs"), codegen::parser(&grammar, "facet")?)?;
    fs::write(
        out.join("messages.rs"),
        codegen::parser(&messages::grammar(), "file")?,
    )?;
    fs::write(
        out.join("numbers.rs"),
        codegen::parser_with_reductions(&languages::arithmetic(), "expr", |name| {
            matches!(name, "term" | "number")
        })?,
    )?;
    fs::write(
        out.join("words.rs"),
        codegen::parser_with_reductions(&languages::shapes(), "root", |name| {
            matches!(name, "word" | "digits" | "digit" | "item")
        })?,
    )?;
    let captures = languages::captures();
    fs::write(out.join("pair.rs"), codegen::parser(&captures, "pair")?)?;
    fs::write(
        out.join("captures.rs"),
        codegen::bindings(&captures, "pair", None)?,
    )?;
    fs::write(out.join("shadow.rs"), codegen::parser(&captures, "file")?)?;
    fs::write(
        out.join("override.rs"),
        codegen::bindings(&captures, "expr", Some("pair"))?,
    )?;
    let lists = languages::lists();
    fs::write(out.join("list.rs"), codegen::parser(&lists, "list")?)?;
    fs::write(
        out.join("cons.rs"),
        codegen::bindings(&lists, "list", Some("cons"))?,
    )?;
    fs::write(
        out.join("dotted.rs"),
        codegen::bindings(&lists, "dotted-tail", None)?,
    )?;

    fs::write(
        out.join("json.rs"),
        codegen::document(include_str!("json.arbeto"), &[], "document")?,
    )?;
    for (name, grammar, root) in [
        ("interloko", languages::interloko(), "source-file"),
        ("prefixes", languages::prefixes(), "root"),
        ("shapes", languages::shapes(), "root"),
        ("arithmetic", languages::arithmetic(), "expr"),
        ("ordered", languages::ordered(), "root"),
        ("cuts", languages::cuts(), "root"),
        ("smalltalk", languages::smalltalk(), "method"),
        ("moo", languages::moo(), "verb"),
    ] {
        fs::write(
            out.join(format!("{name}.rs")),
            codegen::parser(&grammar, root)?,
        )?;
    }
    for (name, source) in [
        (
            "direct_nest",
            "rule file = (nest(`«`, `x`, `»`) | nest(`«`, `y`, `»`))+",
        ),
        (
            "test_nest",
            "rule file = !nest(`(`, nest(`(`, `x`, `)`), `)`) [a-z]*",
        ),
        (
            "retry_nest",
            "
            rule file = [(] child [)] `!` | nest(`(`, child, `)`) | child `z` | child `w`
            rule child = nest(`(`, child?, `)`) | `x`
        ",
        ),
        (
            "cut_nest",
            "
            rule file = nest(`(`, value:^item, `)`) `!` | nest(`(`, item, `)`)
            rule item = nest(`[`, item `!`, `]`) | nest(`[`, item, `]`) | `x`
        ",
        ),
    ] {
        fs::write(
            out.join(format!("{name}.rs")),
            codegen::parser(&Grammar::compile(source)?, "file")?,
        )?;
    }
    // Exercise nullable roots and speculative callbacks in the prefix tests.
    let probe = Grammar::compile(
        "
        rule record = symbol | `(` nested:record `)` | (&word !reserved word `;`)?
        rule trivia raw = [\\s]+ | comment
        rule comment = `{` until(`end`) `end`
        rule symbol raw = [λ]
        rule word token = [a-z]+
        rule reserved = `end`
    ",
    )?;
    fs::write(out.join("probe.rs"), codegen::parser(&probe, "record")?)?;
    fs::write(
        out.join("forwarded.rs"),
        codegen::parser(&languages::forwarded(), "root")?,
    )?;
    let cycle = Grammar::compile(
        "
        rule root = prefix x
        rule prefix = [a]
        rule x = y [x] | [z]
        rule y = x [y] | [z]
    ",
    )?;
    fs::write(out.join("cycle.rs"), codegen::parser(&cycle, "root")?)?;
    Ok(())
}
