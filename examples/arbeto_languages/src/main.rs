//! Run an Arbeto grammar against the included sample, a file or standard input.

use std::io::{self, Read};
use std::{env, fs, process::ExitCode};

use arbeto::{Grammar, Parse, parse_grammar_source};

mod smalltalk;
mod turtle;

const USAGE: &str = "usage: arbeto_languages smalltalk [--format [--width N]|--rename OLD NEW|--round-trip|--highlight|--recover] [file|-]\n       arbeto_languages turtle [--format [--width N] [--range START..END] [--edits]|--round-trip|--highlight|--recover] [file|-]";

enum Command {
    Run(fn(&str) -> Result<String, String>),
    Recover,
    Rename(String, String),
    FormatSmalltalk(usize),
    FormatTurtle {
        width: usize,
        range: Option<arbeto::Span>,
        edits: bool,
    },
}

fn format_command(
    language: &str,
    args: &mut std::iter::Peekable<impl Iterator<Item = String>>,
) -> Result<Command, String> {
    let mut width = None;
    let mut range = None;
    let mut edits = false;
    while let Some(flag) = args.next_if(|s| s.starts_with("--")) {
        match flag.as_str() {
            "--width" if width.is_none() => {
                width = Some(
                    args.next()
                        .and_then(|s| s.parse().ok())
                        .filter(|&w| w > 0)
                        .ok_or("expected a positive width")?,
                );
            }
            "--range" if language == "turtle" && range.is_none() => {
                let value = args.next().ok_or(USAGE)?;
                let (start, end) = value.split_once("..").ok_or(USAGE)?;
                range = Some(arbeto::Span::new(
                    start.parse().map_err(|_| USAGE)?,
                    end.parse().map_err(|_| USAGE)?,
                ));
            }
            "--edits" if language == "turtle" && !edits => edits = true,
            _ => return Err(USAGE.into()),
        }
    }
    let width = width.unwrap_or(80);
    Ok(match language {
        "smalltalk" => Command::FormatSmalltalk(width),
        _ => Command::FormatTurtle {
            width,
            range,
            edits,
        },
    })
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1).peekable();
    let language = args.next().ok_or(USAGE)?;
    let mode = args.next_if(|s| s.starts_with("--"));
    let sample = match language.as_str() {
        "smalltalk" => smalltalk::SAMPLE,
        "turtle" => turtle::SAMPLE,
        _ => return Err(USAGE.into()),
    };
    let command = match (language.as_str(), mode.as_deref()) {
        ("smalltalk", None) => Command::Run(smalltalk::parse),
        ("turtle", None) => Command::Run(turtle::parse),
        ("smalltalk", Some("--round-trip")) => Command::Run(smalltalk::round_trip),
        ("turtle", Some("--round-trip")) => Command::Run(turtle::round_trip),
        ("smalltalk", Some("--highlight")) => Command::Run(smalltalk::highlight),
        ("turtle", Some("--highlight")) => Command::Run(turtle::highlight),
        (_, Some("--format")) => format_command(&language, &mut args)?,
        ("smalltalk", Some("--rename")) => {
            Command::Rename(args.next().ok_or(USAGE)?, args.next().ok_or(USAGE)?)
        }
        (_, Some("--recover")) => Command::Recover,
        _ => return Err(USAGE.into()),
    };
    let file = args.next();
    if file.as_deref().is_some_and(|s| s.starts_with("--")) || args.next().is_some() {
        return Err(USAGE.into());
    }
    let input = match file.as_deref() {
        None if matches!(command, Command::Recover) && language == "smalltalk" => {
            smalltalk::DAMAGED.to_owned()
        }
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
    let output = match command {
        Command::FormatSmalltalk(width) => smalltalk::format(&input, width)?,
        Command::FormatTurtle {
            width,
            range,
            edits,
        } => {
            let changes = turtle::format_edits(&input, width, range)?;
            if edits {
                for (span, replacement) in changes.edits() {
                    println!("{}..{} {replacement:?}", span.start, span.end);
                }
                return Ok(());
            }
            changes.apply()
        }
        Command::Run(run) => run(&input)?,
        Command::Rename(old, new) => smalltalk::rename(&input, &old, &new)?,
        Command::Recover => return recover(&language, &input),
    };
    print!("{output}");
    Ok(())
}

fn recover(language: &str, input: &str) -> Result<(), String> {
    let report = match language {
        "smalltalk" => smalltalk::recover(input),
        _ => turtle::recover(input),
    };
    let root = report.root();
    for node in root.walk().filter(|n| {
        n.is_rule("unary-send")
            || n.is_rule("keyword")
            || n.is_rule("triple-statement")
            || n.is_rule("return")
            || n.element().kind.role() == arbeto::SyntaxRole::RecoveryError
    }) {
        let span = node.span();
        if let arbeto::SyntaxKind::Missing { rule } = node.element().kind {
            println!("{}..{} missing {rule}", span.start, span.end);
        } else {
            println!(
                "{}..{} {} {:?}",
                span.start,
                span.end,
                node.name().unwrap_or("error"),
                node.text()
            );
        }
    }
    if !report.errors.is_empty() {
        return Err(report
            .errors
            .iter()
            .map(|e| recovery_diagnostic(input, e))
            .collect::<Vec<_>>()
            .join("\n"));
    }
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

fn compile(base: &'static str, layers: &[&'static str]) -> Grammar<'static> {
    Grammar::compose(
        parse_grammar_source(base),
        layers.iter().copied().map(parse_grammar_source),
    )
    .expect("bundled grammar must be valid")
}

fn recognize<'s>(
    grammar: &Grammar<'static>,
    root: &'static str,
    source: &'s str,
) -> Result<Parse<'static, 's>, String> {
    grammar
        .parser()
        .parse(root, source, 0)
        .map_err(|error| diagnostic(source, &error, None))
}

fn diagnostic(source: &str, error: &arbeto::ParseError<'_>, label: Option<&str>) -> String {
    let before = &source[..error.span.start];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    let expected = label.map(str::to_owned).unwrap_or_else(|| {
        error
            .expected
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" or ")
    });
    format!("{line}:{column}: expected {expected}")
}

fn recovery_diagnostic(source: &str, error: &arbeto::ParseError<'_>) -> String {
    let label = error
        .expected
        .contains(&arbeto::ExpectedFragment::Label("expression"))
        .then_some("an expression");
    let prefix = source[..error.span.start]
        .rsplit('\n')
        .next()
        .unwrap_or_default();
    let text = source[error.span.start - prefix.len()..]
        .lines()
        .next()
        .unwrap_or_default();
    let indent: String = prefix
        .chars()
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect();
    format!("{}\n{text}\n{indent}^", diagnostic(source, error, label))
}
