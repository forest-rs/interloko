//! Format or highlight source directly, without loading or running a program.

use std::fmt::Write;
use std::io::{self, IsTerminal};
use std::path::Path;

use interloko_compiler::grammar_frontend::{
    GrammarFrontendRegistry,
    tooling::{Highlight, SourceTools},
};
use interloko_compiler::syntax::Span;

use super::{LabError, Result, parse_grammar_environment, read_path};

pub(super) fn command(args: &[String]) -> Result<()> {
    let format = args[0] == "format";
    let usage = || {
        LabError::Usage(if format {
            "usage: interloko_lab format [--width N] [--range START..END] [--check|--edits] <file.loko|->"
                .into()
        } else {
            "usage: interloko_lab highlight [--color|--spans] <file.loko|->".into()
        })
    };
    let mut args = args[1..].iter().map(String::as_str);
    let mut width = 80;
    let mut check = false;
    let mut show_edits = false;
    let mut selection = None;
    let mut color = None;
    let mut input = None;
    while let Some(arg) = args.next() {
        match arg {
            "--width" if format => {
                width = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(usage)?;
            }
            "--range" if format && selection.is_none() => {
                let (start, end) = args
                    .next()
                    .and_then(|s| s.split_once(".."))
                    .ok_or_else(usage)?;
                selection = Some(Span::new(
                    start.parse().map_err(|_| usage())?,
                    end.parse().map_err(|_| usage())?,
                ));
            }
            "--check" if format && !show_edits => check = true,
            "--edits" if format && !check => show_edits = true,
            "--color" | "--spans" if !format && color.is_none() => color = Some(arg == "--color"),
            path if input.is_none() && (path == "-" || !path.starts_with('-')) => {
                input = Some(path)
            }
            _ => return Err(usage()),
        }
    }
    let path = input.ok_or_else(usage)?;
    let source = if path == "-" {
        io::read_to_string(io::stdin()).map_err(|error| LabError::Io {
            path: path.into(),
            error,
        })?
    } else {
        read_path(path)?
    };
    let environment = parse_grammar_environment(
        Path::new(path),
        &source,
        &GrammarFrontendRegistry::builtin(),
    )?;
    let failed = |e| LabError::Source(format!("{path}: {e}"));
    let tools = SourceTools::new(&environment).map_err(failed)?;
    if format {
        let edits = match selection {
            Some(range) => tools.format_range(&source, width, range),
            None => tools.format(&source, width),
        }
        .map_err(failed)?;
        if show_edits {
            for (span, replacement) in edits.edits() {
                println!("{}..{} {replacement:?}", span.start, span.end);
            }
        } else if !check {
            print!("{}", edits.apply());
        } else if edits.edits().len() > 0 {
            return Err(LabError::Source(format!("{path} needs formatting")));
        }
    } else {
        let highlights = tools.highlight(&source).map_err(failed)?;
        let color = color.unwrap_or_else(|| {
            io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
        });
        print!("{}", render(&source, &highlights, color));
    }
    Ok(())
}

fn render(source: &str, highlights: &[Highlight], color: bool) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    for &Highlight { span, scope } in highlights {
        let text = &source[span.start..span.end];
        if color {
            out.push_str(&source[cursor..span.start]);
            let style = match scope.split('.').next().unwrap() {
                "comment" => "90",
                "keyword" => "1;35",
                "type" | "number" | "boolean" => "36",
                "string" | "symbol" | "character" => "32",
                "function" | "value" => "1;34",
                "error" => "4;31",
                "operator" | "property" | "argument" => "33",
                _ => "39",
            };
            write!(out, "\x1b[{style}m{text}\x1b[0m").unwrap();
            cursor = span.end;
        } else {
            writeln!(out, "{}..{} {scope} {text:?}", span.start, span.end).unwrap();
        }
    }
    if color {
        out.push_str(&source[cursor..]);
    }
    out
}
