//! Generate one Rust module per entry point.
use arbeto::{Grammar, codegen};
use std::{env, fs, path::PathBuf};

mod messages;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let grammar = Grammar::compile(include_str!("facet.arbeto"))?;
    fs::write(out.join("facet.rs"), codegen::reduce(&grammar, "facet")?)?;
    fs::write(
        out.join("messages.rs"),
        codegen::reduce(&messages::grammar(), "file")?,
    )?;
    // Exercise nullable roots and speculative callbacks in the prefix tests.
    let probe = Grammar::compile(
        "
        rule record = (&word !reserved word `;`)?
        rule word token = [a-z]+
        rule reserved = `end`
    ",
    )?;
    fs::write(out.join("probe.rs"), codegen::reduce(&probe, "record")?)?;
    Ok(())
}
