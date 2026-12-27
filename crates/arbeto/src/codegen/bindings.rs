//! Generate checked views independently of the recognition backend.
use super::*;
use crate::RuleExpression as Expr;

#[derive(Clone, Copy, PartialEq)]
enum Count {
    One,
    Optional,
    Many,
}

// A binding labels emitted children. A call can splice several children,
// and an unbound inline helper can add captures with the caller's names.
// Follow each spliced declaration once, including recursive helpers.
fn collect<'a, 'g>(
    grammar: &'a Grammar<'g>,
    target: &ResolvedRule<'a, 'g>,
    index: usize,
) -> BTreeMap<&'g str, Count> {
    use crate::grammar::program::Call;
    use Count::*;

    let mut fields = BTreeMap::new();
    let mut expanded = BTreeSet::new();
    let mut pending = Vec::new();
    let scope = |rule: &ResolvedRule<'a, 'g>, i| {
        let owner = rule.owner;
        (
            owner.branch(owner.origins(rule.rule.name), i),
            rule.rule.params.as_slice(),
        )
    };
    let body = &target.rule.expression.alternatives()[index];
    pending.push((scope(target, index), body, One));
    while let Some((context, expr, count)) = pending.pop() {
        let (author, params) = context;
        let resolve = |child: &Expr<'g>| {
            if matches!(child, Expr::Rule(name) if params.contains(name)) {
                return None;
            }
            let (lookup, slot) = Call::bind(author, child)?.target(grammar, author)?;
            lookup.resolve_call(slot)
        };
        let optional = if count == Many { Many } else { Optional };
        match expr {
            Expr::Transform { input, .. } | Expr::Cut(input) | Expr::Nest { body: input, .. } => {
                pending.push((context, input, count))
            }
            Expr::Alternative { inner, .. } => pending.push((context, inner.as_ref(), count)),
            Expr::Sequence(parts) | Expr::Choice(parts) => {
                let count = if matches!(expr, Expr::Choice(_)) {
                    optional
                } else {
                    count
                };
                pending.extend(parts.iter().map(|part| (context, part, count)));
            }
            Expr::Optional(child) => pending.push((context, child, optional)),
            Expr::OneOrMore(child) | Expr::ZeroOrMore(child) => {
                pending.push((context, child, Many))
            }
            Expr::Named { name, inner } => {
                let mut child = inner.as_ref();
                let mut count = count;
                while let Expr::Optional(item) = child {
                    count = optional;
                    child = item;
                }
                let single = match child {
                    Expr::Rule(_) | Expr::Super(_) => {
                        resolve(child).is_some_and(|r| r.rule.shape != RuleShape::Inline)
                    }
                    Expr::Literal(_)
                    | Expr::AsciiCaselessLiteral(_)
                    | Expr::CharacterClass(_)
                    | Expr::UntilLiteral(_) => true,
                    _ => false,
                };
                fields
                    .entry(*name)
                    .and_modify(|c| *c = Many)
                    .or_insert(if single { count } else { Many });
            }
            Expr::Rule(_) | Expr::Super(_) | Expr::Apply { .. } => {
                let Some(callee) = resolve(expr) else {
                    continue;
                };
                if callee.rule.shape != RuleShape::Inline
                    && !(matches!(expr, Expr::Apply { .. }) && callee.rule.shape == RuleShape::Node)
                {
                    continue;
                }
                if let Expr::Apply { args, .. } = expr {
                    pending.extend(args.iter().map(|arg| (context, arg, Many)));
                }
                if expanded.insert(callee.id) {
                    for (i, branch) in callee.rule.expression.alternatives().iter().enumerate() {
                        if branch.alternative_name().is_none() && !callee.branch(i).1 {
                            pending.push((scope(&callee, i), branch, Many));
                        }
                    }
                }
            }
            // Lookahead discards its output. Terminals have no bindings.
            _ => {}
        }
    }
    fields
}

/// Emit a Rust module containing a checked `Bindings` view of one rule or
/// labeled alternative. Works with interpreted and generated syntax.
///
/// Pass `None` for a single unlabeled body or `Some("cons")` to select
/// `#cons`. Call `Bindings::cast(node)` once, then use methods named after
/// the explicit bindings. A single capture returns a [`crate::SyntaxNode`],
/// an optional capture returns `Option<SyntaxNode>`, and repeated captures
/// and groups return iterators. Captures spliced from inline helpers
/// also return iterators, since a single call can emit several children.
/// Iterators borrow the tree and can outlive the view. No syntax or
/// source text is copied.
///
/// Hyphens become underscores. Ambiguous names and unsupported identifiers
/// fail generation. The view checks the rule name, label, authored branch
/// and single-capture counts. A shadowed `super` branch cannot stand in for
/// an override. Pass nodes from the same grammar stack in the same order,
/// since declaration positions can recur in unrelated grammars.
/// Use the original tree for recovery diagnostics and unbound children.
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
    let index = match label {
        Some(label) => branches
            .iter()
            .position(|b| b.alternative_name() == Some(label)),
        None if branches.len() == 1 && branches[0].alternative_name().is_none() => Some(0),
        None => None,
    }
    .ok_or_else(|| fail("missing or ambiguous alternative"))?;
    let (origin, _) = target.branch(index);
    let declaration = origin.declaration.index();
    let branch = origin.index;
    let fields = collect(grammar, &target, index);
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
#[allow(dead_code, reason = \"consumers choose which captures to read\")]
pub struct Bindings<'t, 'g, 's> {{
    node: {node},
{members}}}

#[allow(dead_code, non_snake_case, reason = \"optional accessors follow the authored capture names\")]
impl<'t, 'g, 's> Bindings<'t, 'g, 's> {{
    /// Check the authored branch and cardinality of its direct captures.
    pub fn cast(node: {node}) -> Option<Self> {{
        let element = node.element();
        let origin = element.origin?;
        if (node.name(), element.alternative_name) != (Some({rule:?}), {label:?})
            || (origin.declaration.index(), origin.index) != ({declaration}, {branch}) {{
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
