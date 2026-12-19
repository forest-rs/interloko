//! Run an Arbeto grammar against the included sample, a file or standard input.

use std::io::{self, Read};
use std::{env, fs, process::ExitCode};

use arbeto::{CompiledGrammar, RuleNode, interpret_region_compiled, parse_grammar_source_full};

mod smalltalk;
mod turtle;

type Parser = fn(&str) -> Result<String, String>;

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let (sample, parse): (&str, Parser) = match args.next().as_deref() {
        Some("turtle") => (turtle::SAMPLE, turtle::parse),
        Some("smalltalk") => (smalltalk::SAMPLE, smalltalk::parse),
        _ => return Err("usage: arbeto_languages <turtle|smalltalk> [file|-]".into()),
    };
    let input = match args.next().as_deref() {
        None => sample.to_owned(),
        Some("-") => {
            let mut text = String::new();
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| e.to_string())?;
            text
        }
        Some(path) => fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?,
    };
    if args.next().is_some() {
        return Err("expected a single source file".into());
    }
    print!("{}", parse(&input)?);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn compile(base: &'static str, layers: &[&'static str]) -> CompiledGrammar<'static> {
    CompiledGrammar::compose(
        parse_grammar_source_full(base),
        layers.iter().copied().map(parse_grammar_source_full),
    )
    .expect("bundled grammar must be valid")
}

fn recognize<'s>(
    grammar: &CompiledGrammar<'static>,
    root: &'static str,
    source: &'s str,
) -> Result<RuleNode<'static, 's>, String> {
    interpret_region_compiled(grammar, root, source, 0)
        .map(|parse| parse.root)
        .map_err(|error| {
            let before = &source[..error.span.start];
            let line =
                before.lines().count() + usize::from(before.is_empty() || before.ends_with('\n'));
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            format!("{line}:{column}: expected {:?}", error.expected)
        })
}
