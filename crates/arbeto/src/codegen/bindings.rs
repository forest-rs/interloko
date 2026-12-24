//! Generate checked views independently of the recognition backend.
use super::*;
use crate::RuleExpression as Expr;

#[derive(Clone, Copy, PartialEq)]
enum Count {
    One,
    Optional,
    Many,
}

// Bindings label emitted children, not necessarily one node per call.
// Be conservative about groups, splicing and multiple uses of one name.
fn collect<'g>(
    grammar: &Grammar<'g>,
    expr: &Expr<'g>,
    count: Count,
    fields: &mut BTreeMap<&'g str, Count>,
) {
    use Count::*;
    match expr {
        Expr::Transform { input, .. } | Expr::Cut(input) => collect(grammar, input, count, fields),
        Expr::Alternative { inner, .. } => collect(grammar, inner, count, fields),
        Expr::Sequence(parts) | Expr::Choice(parts) => {
            let count = if matches!(expr, Expr::Choice(_)) && count == One {
                Optional
            } else {
                count
            };
            for part in parts {
                collect(grammar, part, count, fields);
            }
        }
        Expr::Optional(child) => collect(
            grammar,
            child,
            if count == Many { Many } else { Optional },
            fields,
        ),
        Expr::OneOrMore(child) | Expr::ZeroOrMore(child) => collect(grammar, child, Many, fields),
        Expr::Named { name, inner } => {
            let mut child = inner.as_ref();
            let mut count = count;
            while let Expr::Optional(item) = child {
                if count == One {
                    count = Optional;
                }
                child = item;
            }
            // An inline rule may contribute several direct children.
            let single_rule = matches!(child, Expr::Rule(name) if grammar.rule(name).is_some_and(|r| r.shape != RuleShape::Inline));
            if !single_rule
                && !matches!(
                    child,
                    Expr::Literal(_)
                        | Expr::AsciiCaselessLiteral(_)
                        | Expr::CharacterClass(_)
                        | Expr::UntilLiteral(_)
                )
            {
                count = Many;
            }
            fields
                .entry(name)
                .and_modify(|c| *c = Many)
                .or_insert(count);
        }
        // Lookahead is discarded and calls own their internal bindings.
        _ => {}
    }
}

/// Emit a Rust module containing a checked `Bindings` view of one rule or
/// labeled alternative. Works with interpreted and generated syntax.
///
/// Pass `None` for a single unlabeled body or `Some("cons")` to select
/// `#cons`. Call `Bindings::cast(node)` once, then use methods named after
/// the explicit bindings. A single capture returns a [`crate::SyntaxNode`],
/// an optional capture returns `Option<SyntaxNode>`, and repeated captures
/// and groups return iterators. The iterators borrow the tree and can
/// outlive the view. No syntax or source text is copied.
///
/// Hyphens become underscores. Ambiguous names and unsupported identifiers
/// fail generation. The view checks the rule name, label and single-capture
/// counts. Pass nodes from the same grammar. Use the original tree for
/// recovery diagnostics and for any children without a binding.
///
/// ```rust
/// use arbeto::{Grammar, codegen};
/// let grammar = Grammar::compile(r"
///     rule list = `(` `)` #empty
///          | `(` first:item rest:item* tail:dotted? `)` #cons
///     rule dotted = `.` item
///     rule item = [a-z]+
/// ")?;
/// let module = codegen::bindings(&grammar, "list", Some("cons"))?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Write `module` to `OUT_DIR/cons.rs` in the build script, then include
/// it in a module named `cons`. Given a list node, `cons::Bindings::cast`
/// returns `None` for the empty branch. On the other branch use
/// `first()`, `rest()` and `tail()` to read the captures directly.
pub fn bindings(
    grammar: &Grammar<'_>,
    rule: &str,
    label: Option<&str>,
) -> Result<String, GenerateError> {
    let target = grammar
        .resolve_rule(rule)
        .ok_or_else(|| GenerateError::UnknownRoot(rule.to_string()))?;
    let fail = |why| unsupported(rule, why);
    if target.rule.shape == RuleShape::Token {
        return Err(fail("opaque token contents"));
    }
    let branches = target.rule.expression.alternatives();
    let body = match label {
        Some(label) => branches
            .iter()
            .find(|b| b.alternative_name() == Some(label)),
        None if branches.len() == 1 && branches[0].alternative_name().is_none() => branches.first(),
        None => None,
    }
    .ok_or_else(|| fail("missing or ambiguous alternative"))?;
    let mut fields = BTreeMap::new();
    collect(grammar, body, Count::One, &mut fields);
    if fields.is_empty() {
        return Err(fail("no explicit bindings"));
    }
    let mut names = BTreeSet::new();
    let mut members = String::new();
    let mut methods = String::new();
    let mut locals = String::new();
    let mut checks = String::new();
    let mut init = String::new();
    let node = "::arbeto::SyntaxNode<'t, 'g, 's>";
    for (i, (binding, count)) in fields.iter().enumerate() {
        let name = binding.replace('-', "_");
        if matches!(
            name.as_str(),
            "" | "_" | "self" | "super" | "Self" | "crate" | "cast"
        ) || name.starts_with(|c: char| c.is_ascii_digit())
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !names.insert(name.clone())
        {
            return Err(fail("unsupported or conflicting binding names"));
        }
        writeln!(methods, "    /// Direct children bound as `{binding}`.").unwrap();
        if *count == Count::Many {
            writeln!(
                methods,
                "    pub fn r#{name}(&self) -> impl Iterator<Item={node}> + use<'t, 'g, 's> {{
        self.node.children_by_binding({binding:?})
    }}"
            )
            .unwrap();
            continue;
        }
        let ty = if *count == Count::One {
            node.to_string()
        } else {
            alloc::format!("Option<{node}>")
        };
        if *count == Count::One {
            writeln!(init, "            field{i}: field{i}?,").unwrap();
        } else {
            writeln!(init, "            field{i},").unwrap();
        }
        writeln!(members, "    field{i}: {ty},").unwrap();
        writeln!(locals, "        let mut field{i} = None;").unwrap();
        writeln!(
            checks,
            "                Some({binding:?}) if field{i}.replace(child).is_some() => return None,"
        )
        .unwrap();
        writeln!(
            methods,
            "    pub fn r#{name}(&self) -> {ty} {{ self.field{i} }}"
        )
        .unwrap();
    }
    let scan = if checks.is_empty() {
        String::new()
    } else {
        alloc::format!(
            "{locals}        for child in node.children() {{
            match child.element().binding_name {{
{checks}                _ => {{}}
            }}
        }}\n"
        )
    };
    Ok(alloc::format!(
        "/// Checked direct captures for one grammar branch.
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub struct Bindings<'t, 'g, 's> {{
    node: {node},
{members}}}

#[allow(dead_code, non_snake_case)]
impl<'t, 'g, 's> Bindings<'t, 'g, 's> {{
    /// Check the rule, label and cardinality of its direct captures.
    pub fn cast(node: {node}) -> Option<Self> {{
        if (node.name(), node.element().alternative_name) != (Some({rule:?}), {label:?}) {{
            return None;
        }}
{scan}        Some(Self {{
            node,
{init}        }})
    }}
{methods}}}
"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_views_fail_during_generation() {
        for source in [
            "rule item = first-item:[a] first_item:[b]",
            "rule item = self:[a]",
            "rule item token = word:[a]",
            "rule item = word:[a] #a | other:[b] #b",
            "rule item = &probe:[a] [a]",
        ] {
            let grammar = Grammar::compile(source).unwrap();
            assert!(bindings(&grammar, "item", None).is_err(), "{source}");
        }
    }
}
