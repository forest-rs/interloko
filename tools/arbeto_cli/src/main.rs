//! Run and inspect Arbeto grammars without a host application.

mod args;

use arbeto::{Grammar, Selectors, SyntaxEvent, codegen, highlight, parse_grammar_source};
use arbeto_railroad::Trace;
use args::{Command, Mode};
use std::{
    env, fs,
    io::{self, Read, Write},
    process::ExitCode,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("arbeto: {e}");
            ExitCode::FAILURE
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn read(path: &str) -> Result<String> {
    fs::read_to_string(path).map_err(|e| format!("{path}: {e}").into())
}

fn run() -> Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    if env::args()
        .skip(1)
        .any(|a| matches!(a.as_str(), "--help" | "-h"))
    {
        writeln!(out, "{}", args::HELP)?;
        return Ok(());
    }
    let (command, paths) = args::parse(env::args().skip(1))?;
    let sources = paths
        .iter()
        .map(|path| read(path))
        .collect::<Result<Vec<_>>>()?;
    let mut grammar = Grammar::compile(&sources[0]).map_err(|e| format!("{}: {e}", paths[0]))?;
    for (path, layer) in paths.iter().zip(&sources).skip(1) {
        grammar
            .push_layer(parse_grammar_source(layer))
            .map_err(|e| format!("{path}: {e}"))?;
    }
    match command {
        Command::Check => writeln!(out, "{} rules", grammar.effective_rules().len())?,
        Command::Diagram(None) => write!(out, "{}", arbeto_railroad::html(&grammar))?,
        Command::Diagram(Some(name)) => {
            let entry = grammar
                .effective_rule(&name)
                .ok_or_else(|| format!("unknown rule {name:?}"))?;
            write!(out, "{}", arbeto_railroad::svg(entry.rule))?;
        }
        Command::Generate(root) => write!(out, "{}", codegen::parser(&grammar, &root)?)?,
        Command::Sample { root, input, mode } => {
            if grammar.effective_rule(&root).is_none() {
                return Err(format!("unknown root rule {root:?}").into());
            }
            let source = if input == "-" {
                let mut text = String::new();
                io::stdin().read_to_string(&mut text)?;
                text
            } else {
                read(&input)?
            };
            sample(&mut out, &grammar, &root, &source, &input, mode)?;
        }
    }
    out.flush()?;
    Ok(())
}

fn sample<'g>(
    out: &mut impl Write,
    grammar: &Grammar<'g>,
    root: &'g str,
    source: &str,
    input: &str,
    mode: Mode,
) -> Result<()> {
    let path = if input == "-" { "<stdin>" } else { input };
    let explain = |error: arbeto::ParseError<'_>| {
        let message = grammar
            .parser()
            .explain(root, source, 0)
            .as_ref()
            .map(diagnostic)
            .unwrap_or_else(|| error.to_string());
        format!("{path}: {message}")
    };
    match mode {
        Mode::Trace => {
            let trace = Trace::parse(grammar, root, source, 0);
            write!(out, "{}", trace.html())?;
            out.flush()?;
            if let Some(report) = trace.failure() {
                return Err(format!("{path}: {}", diagnostic(report)).into());
            }
        }
        Mode::Profile => {
            use std::cmp::Reverse;
            let (parsed, mut rows) = grammar.parser().profile(root, source, 0);
            rows.sort_unstable_by_key(|r| {
                (
                    Reverse(r.failed_bytes),
                    Reverse(r.examined_bytes),
                    r.declaration,
                )
            });
            writeln!(
                out,
                "failed_bytes  lookahead   examined      evals   failures  memo_hits  id  rule"
            )?;
            for r in rows {
                let decl = grammar
                    .declaration(r.declaration)
                    .expect("profiled declaration");
                writeln!(
                    out,
                    "{:12} {:10} {:10} {:10} {:10} {:10} {:3}  {}",
                    r.failed_bytes,
                    r.lookahead_bytes,
                    r.examined_bytes,
                    r.evaluations,
                    r.failures,
                    r.memo_hits,
                    r.declaration.index(),
                    decl.name
                )?;
            }
            out.flush()?;
            if let Some(error) = parsed.errors.first() {
                return Err(format!("{path}: {error}").into());
            }
        }
        Mode::Parse => {
            let mut depth = 0usize;
            let mut status = Ok(());
            grammar
                .parser()
                .visit(root, source, 0, |event| {
                    if status.is_ok() {
                        status = tree_line(out, &mut depth, event);
                    }
                })
                .map_err(explain)?;
            status?;
        }
        Mode::Query(path) => {
            let selectors = read(&path)?;
            let files = [(grammar.name().unwrap_or_default(), selectors.as_str())];
            let roles = Selectors::compile(grammar, "query", &files, |_| true)
                .map_err(|e| format!("{path}:{}: {}", e.line, e.kind))?;
            let tree = grammar.parser().parse(root, source, 0).map_err(explain)?;
            for group in roles.matches(tree.root()) {
                let span = group.node.span();
                writeln!(out, "{}..{} @{}", span.start, span.end, group.role)?;
                for (role, child) in group.captures() {
                    let span = child.span();
                    writeln!(
                        out,
                        "  {}..{} @{role} {:?}",
                        span.start,
                        span.end,
                        child.text()
                    )?;
                }
            }
        }
        Mode::Highlight(path) => {
            let selectors = read(&path)?;
            let files = [(grammar.name().unwrap_or_default(), selectors.as_str())];
            let roles = Selectors::highlights(grammar, &files)
                .map_err(|e| format!("{path}:{}: {}", e.line, e.kind))?;
            let text = highlight::render(grammar, root, source, &roles).map_err(explain)?;
            write!(out, "{text}")?;
        }
    }
    Ok(())
}

fn diagnostic(report: &arbeto::ParseExplanation<'_>) -> String {
    let mut message = report.error.to_string();
    for (index, frame) in report.context.iter().enumerate() {
        message.push_str(if index == 0 { "\n  in " } else { " → " });
        message.push_str(frame.rule);
    }
    message
}

fn tree_line(
    out: &mut impl Write,
    depth: &mut usize,
    event: SyntaxEvent<'_, '_>,
) -> io::Result<()> {
    let (item, token) = match event {
        SyntaxEvent::Start(item) => (item, false),
        SyntaxEvent::Token(item) => (item, true),
        SyntaxEvent::Finish => {
            *depth -= 1;
            return Ok(());
        }
    };
    write!(
        out,
        "{:width$}{}..{} ",
        "",
        item.span.start,
        item.span.end,
        width = *depth * 2
    )?;
    if let Some(name) = item.binding_name {
        write!(out, "{name}:")?;
    }
    write!(out, "{}", item.kind.label())?;
    if let Some(name) = item.alternative_name {
        write!(out, " #{name}")?;
    }
    if token {
        write!(out, " {:?}", item.text)?;
    } else {
        *depth += 1;
    }
    writeln!(out)
}
