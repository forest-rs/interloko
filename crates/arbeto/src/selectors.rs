//! Bind tool-specific roles to retained syntax once per grammar composition.
//! Grammar and syntax stay read-only. The consumer defines the vocabulary.

use alloc::{collections::BTreeMap, format, string::String};

use crate::{AlternativeId, Grammar, RuleExpression, RuleShape, SyntaxElement};

/// A selector file failed to compile. Locations refer to the supplying layer.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct SelectorError {
    /// Grammar layer that supplied the file.
    pub layer: String,
    /// Tool name supplied to [`Selectors::compile`].
    pub tool: String,
    /// One-based line number in the selector file.
    pub line: usize,
    /// What failed on this line.
    pub message: String,
}

impl core::fmt::Display for SelectorError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{}/{}.arbeto:{}: {}",
            self.layer, self.tool, self.line, self.message
        )
    }
}

impl core::error::Error for SelectorError {}

/// Look up tool-specific roles by grammar alternative and incoming binding.
///
/// Each selector line is `[grammar.]rule[#alternative][:binding] @role`.
/// Blank lines and lines starting with `//` are ignored. A grammar prefix
/// selects that ancestor's view of the rule, even under an override.
/// Compile once per grammar. Alternative IDs only have meaning in the
/// composition that produced them. Rebuild the selectors when it changes.
#[derive(Default)]
pub struct Selectors<'r> {
    branches: BTreeMap<AlternativeId, Roles<'r>>,
    fallback: Option<fn(SyntaxElement<'_, '_>) -> Option<&'r str>>,
}

#[derive(Default)]
struct Roles<'r> {
    node: Option<&'r str>,
    bindings: BTreeMap<&'r str, &'r str>,
}

impl<'r> Selectors<'r> {
    /// Compile highlighting files whose scopes are dot-separated names.
    pub fn highlights(
        grammar: &Grammar<'_>,
        files: &[(&str, &'r str)],
    ) -> Result<Self, SelectorError> {
        Self::compile(grammar, "highlight", files, |scope| {
            scope.split('.').all(|part| {
                !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
        })
    }

    /// Each pair names a grammar layer and supplies its selector file.
    /// Layers outside the active composition are ignored. The tool name
    /// identifies the file in errors. The predicate validates each role.
    ///
    /// Apply files in grammar inheritance order. Later assignments replace only the addressed
    /// branch or binding. Discard the whole table if any selector is stale.
    pub fn compile(
        grammar: &Grammar<'_>,
        tool: &str,
        files: &[(&str, &'r str)],
        accepts: impl Fn(&str) -> bool,
    ) -> Result<Self, SelectorError> {
        let mut rules = Self::default();
        for name in grammar.inheritance_chain().iter().filter_map(|g| g.name()) {
            let Some(&(_, source)) = files.iter().find(|(layer, _)| *layer == name) else {
                continue;
            };
            for (i, line) in source.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with("//") {
                    continue;
                }
                rules
                    .assign(grammar, line, &accepts)
                    .map_err(|message| SelectorError {
                        layer: name.into(),
                        tool: tool.into(),
                        line: i + 1,
                        message,
                    })?;
            }
        }
        Ok(rules)
    }

    fn assign(
        &mut self,
        grammar: &Grammar<'_>,
        line: &'r str,
        accepts: impl Fn(&str) -> bool,
    ) -> Result<(), String> {
        let mut words = line.split_whitespace();
        let selector = words.next().unwrap();
        let Some(role) = words
            .next()
            .and_then(|s| s.strip_prefix('@'))
            .filter(|role| !role.is_empty() && words.next().is_none())
        else {
            return Err(format!("expected SELECTOR @role, got {line:?}"));
        };
        if !accepts(role) {
            return Err(format!("unknown role @{role}"));
        }
        let (target, binding) = split(selector, ':');
        let (target, label) = split(target, '#');
        // Qualifying a rule selects the view from that ancestor, e.g. a
        // shadowed declaration still reachable by a super call.
        let (scope, name) = if let Some((layer, name)) = target.split_once('.') {
            let ancestor = grammar
                .inheritance_chain()
                .into_iter()
                .find(|g| g.name() == Some(layer))
                .ok_or_else(|| format!("unknown grammar {layer:?}"))?;
            (ancestor, name)
        } else {
            (grammar, target)
        };
        let rule = scope
            .effective_rule(name)
            .ok_or_else(|| format!("unknown rule {name:?}"))?;
        let mut selected = false;
        for (id, branch) in scope
            .alternative_ids(rule.id)
            .zip(rule.rule.expression.alternatives())
        {
            if label.is_some() && label != branch.alternative_name() {
                continue;
            }
            if let Some(binding) = binding
                && (rule.rule.shape == RuleShape::Token || !binds(branch, binding))
            {
                continue;
            }
            let author = scope
                .declaration(id.declaration)
                .expect("grammar owns branch");
            if rule.rule.shape == RuleShape::Inline
                && branch.alternative_name().is_none()
                && author.action.is_none()
                && author.annotations.is_empty()
            {
                return Err(format!("{target} is inline, select retained syntax"));
            }
            if let Some(binding) = binding {
                self.branches
                    .entry(id)
                    .or_default()
                    .bindings
                    .insert(binding, role);
            } else {
                self.branches.entry(id).or_default().node = Some(role);
            }
            selected = true;
        }
        if !selected {
            return Err(format!(
                "no matching alternative or binding for {selector:?}"
            ));
        }
        Ok(())
    }

    /// Supply roles for otherwise unselected syntax, such as literal
    /// keywords or default trivia that have no grammar declaration.
    /// A matching selector or incoming binding always wins.
    #[must_use]
    pub fn with_fallback(mut self, fallback: fn(SyntaxElement<'_, '_>) -> Option<&'r str>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Look up the role of a branch without consulting its parent.
    pub fn get(&self, element: SyntaxElement<'_, '_>) -> Option<&'r str> {
        element
            .origin
            .and_then(|id| self.branches.get(&id)?.node)
            .or_else(|| self.fallback?(element))
    }

    /// An incoming binding can specialize even an anonymous literal.
    pub fn child(
        &self,
        parent: SyntaxElement<'_, '_>,
        child: SyntaxElement<'_, '_>,
    ) -> Option<&'r str> {
        if let (Some(id), Some(name)) = (parent.origin, child.binding_name)
            && let Some(role) = self.branches.get(&id).and_then(|r| r.bindings.get(name))
        {
            return Some(role);
        }
        self.get(child)
    }
}

fn split(s: &str, separator: char) -> (&str, Option<&str>) {
    s.split_once(separator)
        .map_or((s, None), |(a, b)| (a, Some(b)))
}

// Bindings belong to one branch. Do not descend through rule calls,
// outer bindings or predicates that discard their matched children.
fn binds(branch: &RuleExpression<'_>, binding: &str) -> bool {
    use RuleExpression::*;
    match branch {
        Named { name, .. } => *name == binding,
        Choice(items) | Sequence(items) => items.iter().any(|e| binds(e, binding)),
        Optional(e) | OneOrMore(e) | ZeroOrMore(e) | Cut(e) | Transform { input: e, .. } => {
            binds(e, binding)
        }
        Alternative { inner, .. } => binds(inner, binding),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_grammar_source;

    #[test]
    fn a_dialect_can_specialize_one_branch_and_target_a_shadowed_token() {
        let g = Grammar::compose(
            parse_grammar_source(
                "grammar base
                rule item = word #normal
                rule word token = [a]",
            ),
            [parse_grammar_source(
                "grammar child extends base
                rule item += super.word #original
                rule word token := [b]",
            )],
        )
        .unwrap();
        let rules = Selectors::compile(
            &g,
            "test",
            &[
                ("child", "item#original @special\nbase.word @old"),
                ("base", "item @default\nword @new"),
            ],
            |_| true,
        )
        .unwrap();
        for (source, outer, inner) in [("a", "special", "old"), ("b", "default", "new")] {
            let parse = g.parser().parse("item", source, 0).unwrap();
            let root = parse.matched().unwrap();
            assert_eq!(rules.get(root.element()), Some(outer));
            assert_eq!(
                rules.get(root.find_rule("word").unwrap().element()),
                Some(inner)
            );
        }
    }

    #[test]
    fn a_binding_can_target_only_the_retained_branch_of_an_inline_rule() {
        let g = Grammar::compile(
            "grammar base
            rule root = item
            rule item inline = x:[a] #kept | [z]",
        )
        .unwrap();
        let rules = Selectors::compile(&g, "test", &[("base", "item:x @value")], |_| true).unwrap();
        let tree = g.parser().parse("root", "a", 0).unwrap();
        let item = tree.root().find_rule("item").unwrap();
        let child = item.child_by_binding("x").unwrap();
        assert_eq!(rules.child(item.element(), child.element()), Some("value"));
    }

    #[test]
    fn invalid_selectors_point_at_the_file_and_line_before_matching_input() {
        let g = Grammar::compose(
            parse_grammar_source(
                "grammar base
                rule item = x:word #kept | [z] #gone
                rule word inline = [a]",
            ),
            [parse_grammar_source(
                "grammar child extends base
                rule item -= gone",
            )],
        )
        .unwrap();
        for bad in ["item#gone", "item#kept:y", "missing", "word", "absent.item"] {
            let file = format!("// test\n{bad} @value");
            let result = Selectors::compile(&g, "test", &[("base", &file)], |_| true);
            let error = result.err().unwrap();
            assert_eq!(error.line, 2);
            assert_eq!(error.layer, "base");
            assert_eq!(error.tool, "test");
            assert!(
                format!("{error}").starts_with("base/test.arbeto:2: "),
                "{bad}"
            );
        }
        assert!(
            Selectors::compile(&g, "test", &[("base", "item @unsupported")], |_| false).is_err()
        );
    }
}
