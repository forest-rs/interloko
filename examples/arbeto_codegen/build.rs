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
        codegen::parser_roots_with_reductions(&languages::shapes(), &["root", "item"], |name| {
            matches!(name, "word" | "digits" | "digit" | "item")
        })?,
    )?;
    fs::write(
        out.join("roots.rs"),
        codegen::parser_roots(&languages::shapes(), &["root", "item", "hex", "word-char"])?,
    )?;
    fs::write(
        out.join("records.rs"),
        codegen::document_roots(
            "
        grammar base
        rule editing = name nest(`{`, (property | damaged)*, `}`)
        rule damaged @recover=property = [^;}]+ `;`
        rule record = name nest(`{`, property*, `}`)
        rule property = name `=` name `;`
        rule name lexical token = [a-z]+
    ",
            &["grammar dialect extends base
        rule name := [A-Za-z]+"],
            &["record", "property"],
        )?,
    )?;
    fs::write(
        out.join("typed.rs"),
        codegen::typed_parser(&languages::arithmetic(), &["expr", "number"], |name| {
            name != "atom"
        })?,
    )?;
    let editor = languages::editor();
    let scopes = arbeto::Selectors::highlights(&editor, &[("", languages::SCOPES)])?;
    fs::write(
        out.join("editor.rs"),
        codegen::parser_roots(&editor, &["file", "editing"])? + &codegen::selectors(&scopes)?,
    )?;
    fs::write(
        out.join("editor_views.rs"),
        codegen::views_from(&editor, &["file"])?,
    )?;
    let query = arbeto::Selectors::compile(
        &editor,
        "query",
        &[(
            "",
            "
        declaration @definition
        declaration:key @name
        `=` @punctuation
    ",
        )],
        |_| true,
    )?;
    fs::write(out.join("query.rs"), codegen::selectors(&query)?)?;
    let blocks = languages::blocks();
    fs::write(
        out.join("blocks.rs"),
        codegen::parser(&blocks, "file")? + &codegen::views(&blocks, &["file", "block"])?,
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
        codegen::views(&captures, &["expr"])?,
    )?;
    let lists = languages::lists();
    fs::write(out.join("list.rs"), codegen::parser(&lists, "list")?)?;
    fs::write(
        out.join("lists.rs"),
        codegen::views_from(&lists, &["list"])?,
    )?;

    fs::write(
        out.join("json.rs"),
        codegen::document(include_str!("json.arbeto"), &[], "document")?,
    )?;
    for (name, grammar, root) in [
        ("interloko", languages::interloko(), "source-file"),
        ("prefixes", languages::prefixes(), "root"),
        ("lexical", languages::lexical(), "file"),
        ("basic", languages::basic(), "line"),
        ("shapes", languages::shapes(), "root"),
        ("arithmetic", languages::arithmetic(), "expr"),
        ("assignment", languages::assignment(), "expr"),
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
    let probe = languages::probe();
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
