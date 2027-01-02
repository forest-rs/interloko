//! Resolve rule and label spellings once, while linking the parser.
use super::*;

/// Generate a [multi-root parser](parser_roots) with a grammar-specific
/// `Reducer<'s>`. Its `finish` method receives a `Reduction<'s>` with a
/// `Rule` enum, optional `Label`, original branch ID, source span and text.
/// Override `capture` to receive successful binding expressions as
/// `Capture<'s>` values, including their `Binding`, exact source text,
/// absolute span and the output marks surrounding their children.
/// The [transactional contract](crate::Reducer) is unchanged.
///
/// The predicate selects callbacks at build time as in
/// [`parser_roots_with_reductions`]. All roots share the same types.
/// A rule and its overrides share one variant. Use `origin` to distinguish
/// their declarations. Labels with the same spelling share a variant too.
///
/// # Errors
///
/// In addition to [`parser_roots`] errors, selected rules, bindings and labels
/// must produce valid, distinct Rust variants within their respective enums.
pub fn typed_parser(
    grammar: &Grammar<'_>,
    roots: &[&str],
    keep: impl Fn(&str) -> bool,
) -> Result<String, GenerateError> {
    generate(grammar, roots, Interface::Typed, keep)
}

fn variants(out: &mut String, ty: &str, names: BTreeSet<&str>) -> Result<(), GenerateError> {
    let mut used = BTreeMap::new();
    writeln!(
        out,
        r#"
/// {ty} names from the selected grammar productions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code, clippy::enum_variant_names, reason = "variants follow the grammar")]
pub enum {ty} {{"#
    )
    .unwrap();
    for name in names {
        let ident = type_name(name)?;
        register(&mut used, &ident, name)?;
        writeln!(out, "    /// `{name}`\n    {ident},").unwrap();
    }
    out.push_str("}\n");
    writeln!(
        out,
        r#"
#[allow(dead_code, reason = "converting grammar spellings is optional")]
impl {ty} {{
    /// Grammar spelling for diagnostics.
    pub const fn name(self) -> &'static str {{
        match self {{"#
    )
    .unwrap();
    for (ident, name) in &used {
        writeln!(out, "            Self::{ident} => {name:?},").unwrap();
    }
    out.push_str("        }\n    }\n");
    if used.is_empty() {
        out.push_str("    /// No spellings are selected.\n    pub fn from_name(_: &str) -> Option<Self> { None }\n}\n");
        return Ok(());
    }
    out.push_str(
        r#"
    /// Look up a spelling, for example from an interpreted syntax tree.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
"#,
    );
    for (ident, name) in &used {
        writeln!(out, "            {name:?} => Some(Self::{ident}),").unwrap();
    }
    out.push_str("            _ => None,\n        }\n    }\n}\n");
    Ok(())
}

pub(super) fn emit(out: &mut String, rules: &Rules<'_, '_>) -> Result<(), GenerateError> {
    // Parameter instantiations and inherited edits can share origins.
    // The declaration determines the rule even for an inherited branch.
    let mut declarations = BTreeMap::new();
    let mut labels = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    for rule in rules.values().filter(|r| r.reduce) {
        let target = &rule.target;
        if target.rule.shape != RuleShape::Token {
            let (program, def) = target.program();
            for pc in def.body.clone() {
                if let Op::Bind(name) = program.op(pc) {
                    bindings.insert(rule.symbols.id(name), name);
                }
            }
        }
        for (i, branch) in target.rule.expression.alternatives().iter().enumerate() {
            let origin = target.branch(i).0;
            declarations.insert(origin.declaration.index(), target.rule.name);
            if let Some(label) = branch.alternative_name() {
                labels.insert(origin, label);
            }
        }
    }
    variants(out, "Rule", declarations.values().copied().collect())?;
    variants(out, "Label", labels.values().copied().collect())?;
    variants(out, "Binding", bindings.values().copied().collect())?;
    let mut capture = String::new();
    for (id, name) in bindings {
        writeln!(
            capture,
            "            {id} => Binding::{},",
            type_name(name)?
        )
        .unwrap();
    }
    let mut dispatch = String::new();
    for (index, name) in declarations {
        writeln!(
            dispatch,
            "            {index} => Rule::{},",
            type_name(name)?
        )
        .unwrap();
    }
    let mut alternatives = String::new();
    for (id, label) in labels {
        writeln!(
            alternatives,
            "            ({}, {}) => Some(Label::{}),",
            id.declaration.index(),
            id.index,
            type_name(label)?
        )
        .unwrap();
    }
    writeln!(out, r#"
/// A speculative match. Text borrows the input and spans use file coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reduction<'s> {{
    /// Completed rule.
    pub rule: Rule,
    /// Winning branch label, when present.
    pub label: Option<Label>,
    /// Authored declaration and branch, including inherited alternatives.
    pub origin: ::arbeto::AlternativeId,
    /// Absolute byte range.
    pub span: ::arbeto::Span,
    /// Exact matched input.
    pub text: &'s str,
}}

/// One successful binding expression, including trivia consumed within it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capture<'s> {{
    /// Grammar binding name.
    pub binding: Binding,
    /// Absolute byte range of the bound expression.
    pub span: ::arbeto::Span,
    /// Original source for that range.
    pub text: &'s str,
    /// Output marks before and after the expression, not byte offsets.
    pub marks: ::core::ops::Range<usize>,
}}

/// Transactional output. See [`::arbeto::Reducer`] for the rollback contract.
pub trait Reducer<'s> {{
    /// Returning an error aborts the entire parse.
    type Error;
    /// Save the current output position.
    fn mark(&self) -> usize;
    /// Restore all state to a previously saved position.
    fn rollback(&mut self, mark: usize);
    /// Reduce a match after its children, starting at their saved mark.
    fn finish(&mut self, item: Reduction<'s>, from: usize) -> Result<(), Self::Error>;
    /// Called after a binding succeeds in a selected rule. Like finish,
    /// this can be rolled back. A growing left operand is reported after
    /// the tail succeeds, with the marks of the original left operand.
    fn capture(&mut self, _item: Capture<'s>) -> Result<(), Self::Error> {{ Ok(()) }}
    /// Leave this false when consuming captures. Replay only records finishes.
    /// Opt into [append-only replay](::arbeto::Reducer::supports_replay).
    #[allow(dead_code, reason = "only shared prefixes consult the replay policy")]
    fn supports_replay(&self) -> bool {{ false }}
}}

struct Adapter<'a, R>(&'a mut R);

impl<'s, R: Reducer<'s>> Output<'s> for Adapter<'_, R> {{
    const SYNTAX: bool = false;
    const CAPTURES: bool = true;
    fn tree(&mut self) -> Option<&mut ::arbeto::__generated::Tree> {{ None }}
    type Error = R::Error;
    fn mark(&self) -> usize {{ self.0.mark() }}
    fn rollback(&mut self, mark: usize) {{ self.0.rollback(mark) }}
    #[inline]
    #[allow(clippy::match_single_binding, unreachable_code, unused_variables,
        reason = "some grammars have no selected bindings")]
    fn capture(&mut self, name: usize, text: &'s str, span: ::arbeto::Span, marks: ::core::ops::Range<usize>)
        -> Result<(), Self::Error>
    {{
        let binding = match name {{
{capture}            _ => unreachable!("unselected binding"),
        }};
        self.0.capture(Capture {{ binding, text, span, marks }})
    }}

    #[inline]
    #[allow(clippy::match_single_binding, unreachable_code, unused_variables,
        reason = "the selected grammar can have no labels or reductions")]
    fn complete(&mut self, item: ::arbeto::Reduction<'static, 's>, from: usize,
        _: ::arbeto::RuleShape, _: Option<usize>) -> Result<(), Self::Error> {{
        let origin = item.origin;
        let declaration = origin.declaration.index();
        let rule = match declaration {{
{dispatch}            _ => unreachable!("unselected reduction"),
        }};
        let label = match (declaration, origin.index) {{
{alternatives}            _ => None,
        }};
        self.0.finish(Reduction {{ rule, label, origin, span: item.span, text: item.text }}, from)
    }}
}}"#).unwrap();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_selected_names_need_distinct_variants() {
        for source in [
            "rule root = a-b | a_b\nrule a-b = [a]\nrule a_b = [b]",
            "rule root = item\nrule item = [a] #a-b | [b] #a_b",
            "rule root = item\nrule item = a-b:[a] a_b:[b]",
        ] {
            let grammar = Grammar::compile(source).unwrap();
            assert!(matches!(
                typed_parser(&grammar, &["root"], |_| true),
                Err(GenerateError::NameConflict { .. })
            ));
            typed_parser(&grammar, &["root"], |name| name == "root").unwrap();
        }
    }
}
