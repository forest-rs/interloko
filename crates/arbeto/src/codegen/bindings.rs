//! Generate checked views independently of the recognition backend.
use super::*;
use crate::RuleExpression as Expr;

#[derive(Clone, Copy, PartialEq)]
enum Count {
    One,
    Optional,
    Many,
}

struct Field {
    count: Count,
    child: Option<DeclarationId>,
}

// A binding labels emitted children. A call can splice several children,
// and an unbound inline helper can add captures with the caller's names.
// Follow each spliced declaration once, including recursive helpers.
fn collect<'a, 'g>(
    grammar: &'a Grammar<'g>,
    target: &ResolvedRule<'a, 'g>,
    index: usize,
) -> BTreeMap<&'g str, Field> {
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
                // Cuts affect commitment, not the emitted children. Once
                // repeated, a capture stays plural through inner optionals.
                loop {
                    match child {
                        Expr::Cut(inner) => child = inner,
                        Expr::Optional(inner) => {
                            if count == One {
                                count = Optional;
                            }
                            child = inner;
                        }
                        Expr::ZeroOrMore(inner) | Expr::OneOrMore(inner) => {
                            count = Many;
                            child = inner;
                        }
                        _ => break,
                    }
                }
                let callee = resolve(child);
                let single = match child {
                    Expr::Rule(_) | Expr::Super(_) => callee
                        .as_ref()
                        .is_some_and(|r| r.rule.shape != RuleShape::Inline),
                    Expr::Literal(_)
                    | Expr::AsciiCaselessLiteral(_)
                    | Expr::CharacterClass(_)
                    | Expr::UntilLiteral(_) => true,
                    _ => false,
                };
                let target = callee
                    .filter(|r| r.rule.shape == RuleShape::Node && r.rule.params.is_empty())
                    .map(|r| r.id);
                fields
                    .entry(*name)
                    .and_modify(|f: &mut Field| {
                        f.count = Many;
                        if f.child != target {
                            f.child = None;
                        }
                    })
                    .or_insert(Field {
                        count: if single { count } else { Many },
                        child: target,
                    });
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
/// source text is copied. Use `view.syntax()` for the original node and
/// `view.syntax().span()` for its full source range. The method names
/// `cast` and `syntax` are reserved.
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
    branch_view(&target, index, "Bindings", &fields, &BTreeMap::new())
}

/// Generate one module of checked syntax views for selected rules.
/// To follow calls from entry rules automatically, use [`views_from`].
///
/// A single unlabeled rule produces a struct like [`bindings()`]. When
/// a direct capture's target is also selected, you get the same
/// [typed accessors](views_from) as with automatic discovery.
///
/// Label each branch of a choice to get an exhaustive enum.
/// For example, `list-expr` becomes `ListExpr`. Its `#cons` variant carries
/// a `ListExprCons` view of its captures. A branch without captures carries
/// the original [`SyntaxNode`](crate::SyntaxNode).
///
/// Call `ListExpr::cast(node)` to check the rule, label, declaration and
/// capture counts. Call `syntax()` on the enum or a branch view to get
/// the original node. The names `cast` and `syntax` are reserved.
/// Use trees from the same grammar composition. The views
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
    let mut targets = Vec::with_capacity(rules.len());
    for &name in rules {
        let target = grammar
            .resolve_rule(name)
            .ok_or_else(|| GenerateError::UnknownRoot(name.into()))?;
        if target.rule.shape == RuleShape::Token {
            return Err(unsupported(name, "opaque token contents"));
        }
        targets.push(target);
    }
    emit_views(grammar, targets)
}

/// Discover syntax views reachable from one or more entry rules.
///
/// Follows explicit calls (including arguments and predicates) through
/// inherited bodies. Emits views for effective rules with a single body
/// containing bindings or a fully labeled choice. Opaque tokens, plain
/// spliced helpers and unlabeled choices need no Rust type. Their callers
/// can still read the original syntax. Use [`views`] to pick rules by hand.
///
/// For a direct binding like `body:block`, `body()` keeps the syntax node
/// and `body_view()` tries `Block::cast` on demand. An optional child can
/// also be absent. For `items:block*`, `items_views()` yields one
/// `Option<Block>` per capture, preserving failed casts and source order.
/// Groups, mixed targets and calls that may splice or collapse keep just
/// the raw accessor. Use `view.syntax().span()` for source locations,
/// even for views obtained through an iterator. No view owns a tree.
///
/// ```rust
/// use arbeto::{Grammar, codegen};
/// let grammar = Grammar::compile("
///     rule program = items:function*
///     rule function = name:word body:block
///     rule block = `{` value:word `}`
///     rule word lexical token = [a-z]+
/// ")?;
/// let module = codegen::views_from(&grammar, &["program"])?;
/// # assert!(module.contains("pub fn body_view("));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// Unknown roots, an empty root list and conflicting Rust names fail
/// generation. Entry rules without views can still lead to child views.
pub fn views_from(grammar: &Grammar<'_>, roots: &[&str]) -> Result<String, GenerateError> {
    if roots.is_empty() {
        return Err(GenerateError::EmptyRoots);
    }
    let mut pending = Vec::new();
    for &name in roots {
        let rule = grammar
            .resolve_rule(name)
            .ok_or_else(|| GenerateError::UnknownRoot(name.into()))?;
        pending.push(rule.id);
    }
    let entries: BTreeSet<_> = pending.iter().copied().collect();
    let graph = grammar.analyze();
    let mut reached = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !reached.insert(id) {
            continue;
        }
        if let Some(calls) = graph.calls(id) {
            pending.extend(calls.iter().filter_map(|call| call.target));
        }
    }
    let mut targets = Vec::new();
    for rule in grammar.rules() {
        let target = grammar.resolve_rule(rule.name).expect("effective rule");
        if !reached.contains(&target.id) || rule.shape == RuleShape::Token {
            continue;
        }
        let branches = rule.expression.alternatives();
        if branches.iter().any(|b| b.alternative_name().is_none()) {
            let spliced = rule.shape == RuleShape::Inline || !rule.params.is_empty();
            if branches.len() != 1
                || (spliced && !entries.contains(&target.id) && !target.branch(0).1)
                || collect(grammar, &target, 0).is_empty()
            {
                continue;
            }
        }
        targets.push(target);
    }
    emit_views(grammar, targets)
}

fn emit_views<'a, 'g>(
    grammar: &'a Grammar<'g>,
    targets: Vec<ResolvedRule<'a, 'g>>,
) -> Result<String, GenerateError> {
    // Resolve forward references up front, report name collisions in source order.
    let mut children = BTreeMap::new();
    for target in &targets {
        children.insert(target.id, type_name(target.rule.name)?);
    }
    let mut types = BTreeMap::new();
    let mut output = String::new();
    for target in targets {
        let rule = target.rule.name;
        let view = &children[&target.id];
        register(&mut types, view, rule)?;
        let branches = target.rule.expression.alternatives();
        if branches.len() == 1 && branches[0].alternative_name().is_none() {
            let fields = collect(grammar, &target, 0);
            if fields.is_empty() {
                return Err(unsupported(rule, "no explicit bindings"));
            }
            output.push_str(&branch_view(&target, 0, view, &fields, &children)?);
            continue;
        }

        let mut variants = BTreeMap::new();
        let mut members = String::new();
        let mut arms = String::new();
        let mut syntax = String::new();
        for (i, branch) in branches.iter().enumerate() {
            let label = branch
                .alternative_name()
                .ok_or_else(|| unsupported(rule, "unlabeled alternative in a view"))?;
            let variant = type_name(label)?;
            register(&mut variants, &variant, label)?;
            let fields = collect(grammar, &target, i);
            let (payload, value, original) = if fields.is_empty() {
                ("::arbeto::SyntaxNode".into(), "node".into(), "*inner")
            } else {
                let payload = alloc::format!("{view}{variant}");
                register(&mut types, &payload, &alloc::format!("{rule}#{label}"))?;
                output.push_str(&branch_view(&target, i, &payload, &fields, &children)?);
                let value = alloc::format!("{payload}::cast(node)?");
                (payload, value, "inner.syntax()")
            };
            writeln!(syntax, "            Self::{variant}(inner) => {original},").unwrap();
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

    /// Original syntax of the selected branch, including its source span.
    pub fn syntax(&self) -> ::arbeto::SyntaxNode<'t, 'g, 's> {{
        match self {{
{syntax}        }}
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
    fields: &BTreeMap<&str, Field>,
    children: &BTreeMap<DeclarationId, String>,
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
    for (i, (binding, Field { count, child })) in fields.iter().enumerate() {
        let name = binding.replace('-', "_");
        if name == "syntax" {
            return Err(unsupported(
                rule,
                "binding named `syntax` conflicts with syntax()",
            ));
        }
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
        if let Some(ty) = child.and_then(|id| children.get(&id)) {
            let suffix = if *count == Count::Many {
                "views"
            } else {
                "view"
            };
            let method = alloc::format!("{name}_{suffix}");
            if !names.insert(method.clone()) {
                return Err(unsupported(rule, "conflicting typed accessor names"));
            }
            let item = alloc::format!("::core::option::Option<{ty}<'t, 'g, 's>>");
            let (result, body) = match count {
                Count::One => (item, alloc::format!("{ty}::cast(self.r#{name}())")),
                Count::Optional => (item, alloc::format!("self.r#{name}().and_then({ty}::cast)")),
                Count::Many => (
                    alloc::format!("impl ::core::iter::Iterator<Item={item}> + use<'t, 'g, 's>"),
                    alloc::format!("self.r#{name}().map({ty}::cast)"),
                ),
            };
            writeln!(
                methods,
                "    /// Try the `{ty}` view for each `{binding}` capture.
    pub fn {method}(&self) -> {result} {{ {body} }}"
            )
            .unwrap();
        }
        writeln!(methods, "    /// Direct children bound as `{binding}`.").unwrap();
        if *count == Count::Many {
            writeln!(
                methods,
                "    pub fn r#{name}(&self) -> impl ::core::iter::Iterator<Item={node}> + use<'t, 'g, 's> {{
        self.syntax.children_by_binding({binding:?})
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
    syntax: {node},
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
            syntax: node,
{init}        }})
    }}
    /// Original syntax of the matched rule, including its source span.
    pub fn syntax(&self) -> {node} {{ self.syntax }}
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
    fn discovery_follows_cycles_and_keeps_ambiguous_captures_untyped() {
        let grammar = Grammar::compile(
            "
            rule start = `!` tree | [x]
            rule tree = value:leaf child:tree? mixed:tree? mixed:leaf?
            rule leaf = name:[a-z]
            rule unused = self:[a]
        ",
        )
        .unwrap();
        assert_eq!(views_from(&grammar, &[]), Err(GenerateError::EmptyRoots));
        assert_eq!(
            views_from(&grammar, &["absent"]),
            Err(GenerateError::UnknownRoot("absent".into()))
        );
        let generated = views_from(&grammar, &["start"]).unwrap();
        assert!(generated.contains("pub fn value_view("));
        assert!(generated.contains("pub fn child_view("));
        assert!(!generated.contains("mixed_views"));
        assert!(!generated.contains("pub enum Start"));
        assert!(!generated.contains("Unused"));
    }

    #[test]
    fn discovery_keeps_shadowed_calls_distinct_from_overrides() {
        use crate::parse_grammar_source;
        let grammar = Grammar::compose(
            parse_grammar_source(
                "
            grammar base
            rule item = value:child
            rule child = name:[a-z]
        ",
            ),
            [parse_grammar_source(
                "
            grammar dialect extends base
            rule item := old:super.item
        ",
            )],
        )
        .unwrap();
        let generated = views_from(&grammar, &["item"]).unwrap();
        assert!(generated.contains("pub struct Child"));
        assert!(!generated.contains("pub fn old_view("));
    }

    #[test]
    fn selected_and_discovered_views_agree_through_cuts_and_repetition() {
        let grammar = Grammar::compile(
            "
            rule file = item:^block items:(block?)*
            rule block = node:[a-z]
        ",
        )
        .unwrap();
        let selected = views(&grammar, &["file", "block"]).unwrap();
        assert_eq!(selected, views_from(&grammar, &["file"]).unwrap());
        assert!(selected.contains("pub fn item_view("));
        assert!(selected.contains("pub fn items_views("));
        assert!(
            !views(&grammar, &["file"])
                .unwrap()
                .contains("pub fn item_view(")
        );
    }

    #[test]
    fn typed_accessors_cannot_shadow_an_authored_binding() {
        let grammar = Grammar::compile(
            "
            rule file = body:block body-view:[x]
            rule block = word:[a-z]
        ",
        )
        .unwrap();
        assert!(views_from(&grammar, &["file"]).is_err());
        assert!(views(&grammar, &["file", "block"]).is_err());
        assert!(views(&grammar, &["file"]).is_ok());
    }

    #[test]
    fn invalid_views_fail_during_generation() {
        for source in [
            "rule item = first-item:[a] first_item:[b]",
            "rule item = self:[a]",
            "rule item = syntax:[a]",
            "rule item token = word:[a]",
            "rule item = word:[a] #a | other:[b] #b",
            "rule item = &probe:[a] [a]",
        ] {
            let grammar = Grammar::compile(source).unwrap();
            assert!(bindings(&grammar, "item", None).is_err(), "{source}");
        }
    }
}
