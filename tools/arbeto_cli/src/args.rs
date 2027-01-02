use std::collections::BTreeMap;

pub const HELP: &str = "\
Usage: arbeto COMMAND [OPTIONS] BASE.arbeto [LAYER.arbeto ...]

  check                                     Validate a grammar and its layers
  parse      --root NAME                    Show a lossless syntax tree
  profile    --root NAME                    Rank rules by failed recognition work
  query      --root NAME --selectors FILE   Group nodes and their captures
  highlight  --root NAME --selectors FILE   Show highlighted source ranges
  railroad   [--rule NAME | --root NAME]    Draw linked HTML, one SVG (--rule)
                                            or HTML with a sample (--root)
  codegen    --root NAME                    Emit a Rust parser module

Pass layers in composition order. Commands that take a sample read stdin
by default. Use --input FILE to read a file. Offsets are in UTF-8 bytes.

Example:
  arbeto railroad --rule block examples/arbeto_languages/smalltalk.arbeto > block.svg";

pub enum Command {
    Check,
    Diagram(Option<String>),
    Generate(String),
    Sample {
        root: String,
        input: String,
        mode: Mode,
    },
}

pub enum Mode {
    Parse,
    Profile,
    Query(String),
    Highlight(String),
    Trace,
}

pub fn parse(mut args: impl Iterator<Item = String>) -> Result<(Command, Vec<String>), String> {
    let name = args.next().ok_or(HELP)?;
    let mut files = Vec::new();
    let mut flags = BTreeMap::new();
    while let Some(arg) = args.next() {
        if !arg.starts_with('-') {
            files.push(arg);
            continue;
        }
        if !matches!(
            arg.as_str(),
            "--root" | "--rule" | "--input" | "--selectors"
        ) {
            return Err(format!("unknown option {arg}"));
        }
        let value = args
            .next()
            .filter(|s| !s.starts_with('-') || s == "-")
            .ok_or_else(|| format!("{arg} needs a value"))?;
        if flags.insert(arg.clone(), value).is_some() {
            return Err(format!("duplicate option {arg}"));
        }
    }
    let has_root = flags.contains_key("--root");
    let mut required = |flag: &str| {
        flags
            .remove(flag)
            .ok_or_else(|| format!("{name} requires {flag}"))
    };
    let command = match name.as_str() {
        "check" => Command::Check,
        "codegen" => Command::Generate(required("--root")?),
        "railroad" if !has_root => Command::Diagram(flags.remove("--rule")),
        "parse" | "profile" | "query" | "highlight" | "railroad" => {
            let root = required("--root")?;
            let mode = match name.as_str() {
                "profile" => Mode::Profile,
                "query" => Mode::Query(required("--selectors")?),
                "highlight" => Mode::Highlight(required("--selectors")?),
                "railroad" => Mode::Trace,
                _ => Mode::Parse,
            };
            Command::Sample {
                root,
                input: flags.remove("--input").unwrap_or_else(|| "-".into()),
                mode,
            }
        }
        _ => return Err(format!("unknown command {name:?}\n{HELP}")),
    };
    if let Some(flag) = flags.keys().next() {
        return Err(format!("unexpected option {flag} for {name}"));
    }
    if files.is_empty() {
        return Err("expected a grammar file".into());
    }
    Ok((command, files))
}
