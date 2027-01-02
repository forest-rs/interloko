//! Resolve rule and label spellings once, while linking the parser.
use super::*;

/// Generate a [multi-root parser](parser_roots) with a grammar-specific
/// `Reducer<'s>`. Its `finish` method receives a `Reduction<'s>` with a
/// `Rule` enum, optional `Label`, original branch ID, source span and text.
/// The [transactional contract](crate::Reducer) is unchanged.
///
/// The predicate selects callbacks at build time as in
/// [`parser_roots_with_reductions`]. All roots share the same types.
/// A rule and its overrides share one variant. Use `origin` to distinguish
/// their declarations. Labels with the same spelling share a variant too.
///
/// # Errors
///
/// In addition to [`parser_roots`] errors, selected rule names and labels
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
    for rule in rules.values().filter(|r| r.reduce) {
        let target = &rule.target;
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
    /// Opt into [append-only replay](::arbeto::Reducer::supports_replay).
    fn supports_replay(&self) -> bool {{ false }}
}}

struct Adapter<'a, R>(&'a mut R);

impl<'s, R: Reducer<'s>> ::arbeto::Reducer<'static, 's> for Adapter<'_, R> {{
    type Error = R::Error;
    fn mark(&self) -> usize {{ self.0.mark() }}
    fn rollback(&mut self, mark: usize) {{ self.0.rollback(mark) }}
    fn supports_replay(&self) -> bool {{ self.0.supports_replay() }}

    #[inline]
    #[allow(clippy::match_single_binding, unreachable_code, unused_variables,
        reason = "the selected grammar can have no labels or reductions")]
    fn finish(&mut self, item: ::arbeto::Reduction<'static, 's>, from: usize) -> Result<(), Self::Error> {{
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
