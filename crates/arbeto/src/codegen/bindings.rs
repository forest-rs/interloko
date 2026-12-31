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
/// Use [`views`] for several rules or an exhaustive enum for a choice.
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
    let fields = collect(grammar, &target, index);
    if fields.is_empty() {
        return Err(fail("no explicit bindings"));
    }
    branch_view(&target, index, "Bindings", &fields)
}

/// Generate one module of checked syntax views for selected rules.
///
/// A single unlabeled rule produces a struct with the same accessors as
/// [`bindings()`]. Label each branch of a choice to get an exhaustive enum.
/// For example, `list-expr` becomes `ListExpr`. Its `#cons` variant carries
/// a `ListExprCons` view of its captures. A branch without captures carries
/// the original [`SyntaxNode`](crate::SyntaxNode).
///
/// Call `ListExpr::cast(node)` to check the rule, label, declaration and
/// capture counts. Use trees from the same grammar composition. The views
/// work with both generated parsers and [`Grammar::parser`].
///
/// A view needs a retained node. An unlabeled `inline` rule normally
/// splices its children into the caller, as does a parameterized rule
/// with the default shape. Bind the call in its parent or retain the
/// branch with a label or annotation. An `inline` entry keeps its root.
///
/// ```rust
/// use arbeto::{Grammar, codegen};
///
/// let grammar = Grammar::compile("
///     rule list = `(` `)` #empty
///         | `(` first:item rest:item* tail:dotted-tail? `)` #cons
///     rule dotted-tail = `.` cdr:item
///     rule item = [a-z]+
/// ")?;
/// let module = codegen::views(&grammar, &["list", "dotted-tail"])?;
/// # assert!(module.contains("pub enum List<"));
/// # assert!(module.contains("pub struct DottedTail<"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// Select non-token rules with explicit bindings or fully labeled branches.
/// Rule and label names follow the [entry name rules](crate::codegen::parser_roots).
/// Conflicting type, variant or accessor names fail generation.
pub fn views(grammar: &Grammar<'_>, rules: &[&str]) -> Result<String, GenerateError> {
    if rules.is_empty() {
        return Err(GenerateError::EmptyRoots);
    }
    let mut output = String::new();
    let mut types = BTreeMap::new();
    for &rule in rules {
        let target = grammar
            .resolve_rule(rule)
            .ok_or_else(|| GenerateError::UnknownRoot(rule.into()))?;
        if target.rule.shape == RuleShape::Token {
            return Err(unsupported(rule, "opaque token contents"));
        }
        let view = type_name(rule)?;
        register(&mut types, &view, rule)?;
        let branches = target.rule.expression.alternatives();
        if branches.len() == 1 && branches[0].alternative_name().is_none() {
            let fields = collect(grammar, &target, 0);
            if fields.is_empty() {
                return Err(unsupported(rule, "no explicit bindings"));
            }
            output.push_str(&branch_view(&target, 0, &view, &fields)?);
            continue;
        }

        let mut variants = BTreeMap::new();
        let mut members = String::new();
        let mut arms = String::new();
        for (i, branch) in branches.iter().enumerate() {
            let label = branch
                .alternative_name()
                .ok_or_else(|| unsupported(rule, "unlabeled alternative in a view"))?;
            let variant = type_name(label)?;
            register(&mut variants, &variant, label)?;
            let fields = collect(grammar, &target, i);
            let (payload, value) = if fields.is_empty() {
                ("::arbeto::SyntaxNode".into(), "node".into())
            } else {
                let payload = alloc::format!("{view}{variant}");
                register(&mut types, &payload, &alloc::format!("{rule}#{label}"))?;
                output.push_str(&branch_view(&target, i, &payload, &fields)?);
                let value = alloc::format!("{payload}::cast(node)?");
                (payload, value)
            };
            writeln!(
                members,
                "    /// Branch `#{label}`.\n    {variant}({payload}<'t, 'g, 's>),"
            )
            .unwrap();
            let (id, _) = target.branch(i);
            writeln!(
                arms,
                "            ({label:?}, {}, {}) => Self::{variant}({value}),",
                id.declaration.index(),
                id.index
            )
            .unwrap();
        }
        writeln!(
            output,
            r#"/// Alternatives of `{rule}`.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code, clippy::enum_variant_names, reason = "variants follow grammar labels")]
pub enum {view}<'t, 'g, 's> {{
{members}}}

#[allow(dead_code, reason = "consumers choose which views to use")]
impl<'t, 'g, 's> {view}<'t, 'g, 's> {{
    /// Check the winning branch and its direct captures.
    pub fn cast(node: ::arbeto::SyntaxNode<'t, 'g, 's>) -> ::core::option::Option<Self> {{
        if node.name() != Some({rule:?}) {{
            return None;
        }}
        let element = node.element();
        let id = element.origin?;
        Some(match (element.alternative_name?, id.declaration.index(), id.index) {{
{arms}            _ => return None,
        }})
    }}
}}"#
        )
        .unwrap();
    }
    Ok(output)
}

fn branch_view(
    target: &ResolvedRule<'_, '_>,
    index: usize,
    view: &str,
    fields: &BTreeMap<&str, Count>,
) -> Result<String, GenerateError> {
    let rule = target.rule.name;
    let label = target.rule.expression.alternatives()[index].alternative_name();
    let (origin, _) = target.branch(index);
    let declaration = origin.declaration.index();
    let branch = origin.index;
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
            return Err(unsupported(
                rule,
                "unsupported or conflicting binding names",
            ));
        }
        writeln!(methods, "    /// Direct children bound as `{binding}`.").unwrap();
        if *count == Count::Many {
            writeln!(
                methods,
                "    pub fn r#{name}(&self) -> impl ::core::iter::Iterator<Item={node}> + use<'t, 'g, 's> {{
        self.node.children_by_binding({binding:?})
    }}"
            )
            .unwrap();
            continue;
        }
        let ty = if *count == Count::One {
            node.to_string()
        } else {
            alloc::format!("::core::option::Option<{node}>")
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
        "/// Checked direct captures for `{rule}`.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = \"consumers choose which captures to read\")]
pub struct {view}<'t, 'g, 's> {{
    node: {node},
{members}}}

#[allow(dead_code, non_snake_case, reason = \"optional accessors follow the authored capture names\")]
impl<'t, 'g, 's> {view}<'t, 'g, 's> {{
    /// Check the authored branch and cardinality of its direct captures.
    pub fn cast(node: {node}) -> ::core::option::Option<Self> {{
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
    fn view_sets_reject_ambiguous_branches_and_type_names() {
        let grammar = Grammar::compile(
            "
            rule list = first:word #cons | `(` `)` #empty
            rule list-cons = value:word
            rule word token = [a-z]+
            rule choice = [a] | [b]
            rule duplicate = [a] #one-two | [b] #one_two
        ",
        )
        .unwrap();
        assert_eq!(views(&grammar, &[]), Err(GenerateError::EmptyRoots));
        assert_eq!(
            views(&grammar, &["list", "list-cons"]),
            Err(GenerateError::NameConflict {
                first: "list#cons".into(),
                second: "list-cons".into()
            })
        );
        assert_eq!(
            views(&grammar, &["duplicate"]),
            Err(GenerateError::NameConflict {
                first: "one-two".into(),
                second: "one_two".into()
            })
        );
        assert_eq!(
            views(&grammar, &["word"]),
            Err(unsupported("word", "opaque token contents"))
        );
        assert_eq!(
            views(&grammar, &["choice"]),
            Err(unsupported("choice", "unlabeled alternative in a view"))
        );
    }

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
