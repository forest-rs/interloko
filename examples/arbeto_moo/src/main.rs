//! Parse a LambdaMOO verb without executing it. The syntax tree retains
//! the input, while the entire AST is addressed by IDs in two flat tables.

mod ast;
mod format;
mod highlight;
mod layout;
mod rules;
#[cfg(test)]
mod tests;
mod textdump;

use std::fmt::Write;
use std::io::{self, Read};
use std::{env, fs, process::ExitCode};

use arbeto::{Grammar, Parse, Parser, line_column_at_byte_offset, parse_grammar_source};
use ast::{Ast, Kind, NodeId};
use rules::Rules;

const SAMPLE: &str = include_str!("../sample.moo");
const USAGE: &str = "usage: arbeto_moo [--moor|--toaststunt] [--ast|--format [--width N]|--highlight|--recover|--round-trip|--textdump|--catalog|--value] [file|-]";

#[cfg(test)]
fn grammar() -> Grammar<'static> {
    dialect(None)
}

fn dialect(name: Option<&str>) -> Grammar<'static> {
    let layers: &[&str] = match name {
        Some("--moor") => &[
            include_str!("../maps.arbeto"),
            include_str!("../moor.arbeto"),
        ],
        Some("--toaststunt") => &[
            include_str!("../maps.arbeto"),
            include_str!("../toaststunt.arbeto"),
        ],
        None => &[],
        _ => unreachable!(),
    };
    compose(std::iter::once(include_str!("../verb.arbeto")).chain(layers.iter().copied()))
}

fn compose(layers: impl IntoIterator<Item = &'static str>) -> Grammar<'static> {
    Grammar::compose(
        parse_grammar_source(include_str!("../numbers.arbeto")),
        layers.into_iter().map(parse_grammar_source),
    )
    .expect("valid MOO grammar layers")
}

struct Verb<'s> {
    syntax: Parse<'static, 's>,
    ast: Ast,
}

impl<'s> Verb<'s> {
    fn parse(grammar: &Grammar<'static>, source: &'s str, offset: usize) -> Result<Self, String> {
        Self::parse_region(&mut grammar.parser(), "verb", source, offset)
    }

    fn parse_region(
        parser: &mut Parser<'_, 'static>,
        rule: &'static str,
        source: &'s str,
        offset: usize,
    ) -> Result<Self, String> {
        let syntax = parser.parse(rule, source, offset).map_err(|error| {
            let detail = parser.grammar().diagnose(rule, source, 0, offset);
            let error = if detail.span.start > error.span.start {
                detail
            } else {
                error
            };
            let (line, column) = line_column_at_byte_offset(source, error.span.start - offset);
            let expected = error
                .expected
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" or ");
            format!("{line}:{column}: expected {expected}")
        })?;
        let ast = Ast::lower(
            syntax
                .root()
                .find_rule("verb")
                .expect("verb in both grammars"),
        )?;
        Ok(Self { syntax, ast })
    }

    fn text(&self, id: NodeId) -> &'s str {
        self.syntax
            .root()
            .text_at(self.ast[id].span)
            .expect("verb node in region")
    }

    fn dump(&self) -> String {
        let mut out = String::new();
        for id in self.ast.ids() {
            let n = &self.ast[id];
            write!(out, "{id} {}..{} {:?}", n.span.start, n.span.end, n.kind).unwrap();
            let children = self.ast.children(id);
            if children.is_empty() {
                write!(out, " {:?}", self.text(id)).unwrap();
            } else {
                for child in children {
                    write!(out, " {child}").unwrap();
                }
            }
            out.push('\n');
        }
        out
    }

    // Inspect every node once. No recursive traversal or parent pointers.
    fn references(&self) -> String {
        let mut refs = Vec::new();
        for id in self.ast.ids() {
            let children = self.ast.children(id);
            match self.ast[id].kind {
                Kind::Object => refs.push((id, "object")),
                Kind::Builtin => refs.push((children[0], "builtin")),
                Kind::Pass => refs.push((children[0], "inherited verb")),
                Kind::Property | Kind::Call => {
                    let receiver = children[0];
                    let name = children[1];
                    let label = match (
                        self.ast[id].kind,
                        self.ast[receiver].kind,
                        self.ast[name].kind,
                    ) {
                        (Kind::Property, Kind::System, _) => "system property",
                        (Kind::Call, Kind::System, _) => "system verb",
                        (Kind::Property, _, Kind::Group) => "computed property",
                        (Kind::Call, _, Kind::Group) => "computed verb",
                        (Kind::Property, _, _) => "property",
                        _ => "verb",
                    };
                    refs.push((name, label));
                }
                _ => {}
            }
        }
        refs.sort_unstable_by_key(|&(id, _)| self.ast[id].span.start);
        let mut out = String::new();
        for (id, label) in refs {
            let span = self.ast[id].span;
            writeln!(
                out,
                "{}..{} {label} {}",
                span.start,
                span.end,
                self.text(id)
            )
            .unwrap();
        }
        out
    }
}

fn recover<'s>(mut g: Grammar<'static>, source: &'s str) -> Parse<'static, 's> {
    g.push_layer(parse_grammar_source(include_str!("../recover.arbeto")))
        .expect("valid editing layer");
    g.parser().parse_recovering("block", source, 0)
}

fn invalid_verb(grammar: &Grammar<'_>, source: &str, offset: usize) -> String {
    // A verb is a repetition. A rejected statement can look like trailing
    // input at its first byte. Replay failures to find the offending token.
    let offset = offset.max(grammar.diagnose("verb", source, 0, 0).span.start);
    let (line, column) = line_column_at_byte_offset(source, offset);
    format!("{line}:{column}: invalid verb")
}

fn highlight_rules(grammar: &Grammar<'_>) -> Result<Rules<'static>, String> {
    Rules::compile(
        grammar,
        "highlight",
        &[
            ("lambdamoo", include_str!("../lambdamoo/highlight.arbeto")),
            ("maps", include_str!("../maps/highlight.arbeto")),
            ("moor", include_str!("../moor/highlight.arbeto")),
            ("toaststunt", include_str!("../toaststunt/highlight.arbeto")),
        ],
        |scope| {
            scope.split('.').all(|part| {
                !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
        },
    )
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1).peekable();
    let tag = args.next_if(|a| matches!(a.as_str(), "--moor" | "--toaststunt"));
    let mode = args.next_if(|arg| arg.starts_with("--"));
    let width = if mode.as_deref() == Some("--format") && args.next_if_eq("--width").is_some() {
        args.next()
            .and_then(|n| n.parse().ok())
            .filter(|&n| n > 0)
            .ok_or("expected a positive width")?
    } else {
        80
    };
    let path = args.next();
    if args.next().is_some()
        || (tag.is_some()
            && matches!(
                mode.as_deref(),
                Some("--textdump" | "--catalog" | "--value")
            ))
    {
        return Err(USAGE.into());
    }
    let source = match path.as_deref() {
        None => SAMPLE.to_owned(),
        Some("-") => {
            let mut text = String::new();
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| e.to_string())?;
            text
        }
        Some(p) => fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?,
    };
    if mode.as_deref() == Some("--value") {
        textdump::parse_value(&source)?.print();
        return Ok(());
    }
    if mode.as_deref() == Some("--catalog") {
        textdump::visit(&source, |_, _| {})?.print();
        return Ok(());
    }
    if mode.as_deref() == Some("--textdump") {
        textdump::visit(&source, |address, verb| {
            println!("{address}");
            print!("{}", verb.references());
        })?;
        return Ok(());
    }
    let grammar = dialect(tag.as_deref());
    if mode.as_deref() == Some("--format") {
        let rules = format::rules(&grammar)?;
        print!("{}", format::format(&grammar, &rules, &source, width)?);
        return Ok(());
    }
    if mode.as_deref() == Some("--highlight") {
        let rules = highlight_rules(&grammar)?;
        print!("{}", highlight::highlight(&grammar, &rules, &source)?);
        return Ok(());
    }
    if mode.as_deref() == Some("--recover") {
        let report = recover(grammar, &source);
        let root = report.root();
        let mut statements: Vec<_> = root
            .walk()
            .filter(|n| n.is_rule("block"))
            .flat_map(|block| block.children())
            .filter(|n| n.name().is_some() || n.element().kind == arbeto::SyntaxKind::RecoveryError)
            .collect();
        statements.sort_by_key(|n| n.span().start);
        for node in statements {
            println!(
                "{}..{} {} {:?}",
                node.span().start,
                node.span().end,
                node.name().unwrap_or("error"),
                node.text()
            );
        }
        if !report.errors.is_empty() {
            return Err(report
                .errors
                .iter()
                .map(|e| {
                    let (line, col) = line_column_at_byte_offset(&source, e.span.start);
                    format!("{line}:{col}: invalid statement")
                })
                .collect::<Vec<_>>()
                .join("\n"));
        }
        return Ok(());
    }
    let verb = Verb::parse(&grammar, &source, 0)?;
    let result = match mode.as_deref() {
        None => verb.references(),
        Some("--ast") => verb.dump(),
        Some("--round-trip") => verb
            .syntax
            .root()
            .leaves()
            .map(|node| node.text())
            .collect(),
        _ => return Err(USAGE.into()),
    };
    print!("{result}");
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
