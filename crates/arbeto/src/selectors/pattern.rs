//! Checked contextual selectors. A simple selector stays on the sorted
//! lookup path. Only guarded or qualified paths need these instructions.
use super::*;
use crate::class::{Class, ClassRef};

#[derive(Clone)]
/// A compiled path with an optional full-text predicate.
pub struct Pattern<'r> {
    pub(super) steps: Rows<'r, Step<'r>>,
    tests: Rows<'r, Test<'r>>,
    pub(super) role: &'r str,
}

#[derive(Clone)]
/// A rule, binding or literal in a generated path.
pub struct Step<'r> {
    ids: Rows<'r, (usize, usize)>,
    literal: Option<&'r str>,
    pub(super) binding: Option<&'r str>,
    descendant: bool,
}

#[derive(Clone)]
/// One literal or character class in a generated text predicate.
pub struct Test<'r> {
    literal: Option<&'r str>,
    ascii: u128,
    unicode: Rows<'r, (char, char)>,
    negated: bool,
    repeat: bool,
    optional: bool,
    last: bool,
}

impl<'r> Test<'r> {
    fn compile(expr: &RuleExpression<'r>, last: bool) -> Option<Self> {
        use RuleExpression::*;
        let (expr, optional, repeat) = match expr {
            ZeroOrMore(e) if last => (&**e, true, true),
            OneOrMore(e) if last => (&**e, false, true),
            Optional(e) if last => (&**e, true, false),
            _ => (expr, false, false),
        };
        let mut test = Self {
            literal: None,
            ascii: 0,
            unicode: Rows::default(),
            negated: false,
            repeat,
            optional,
            last,
        };
        match expr {
            Literal(s) if !optional && !repeat => test.literal = Some(s),
            CharacterClass(s) => {
                let class = Class::new(s);
                let view = class.view();
                test.ascii = view.ascii;
                test.unicode = Rows::Owned(view.unicode.to_vec());
                test.negated = view.negated;
            }
            _ => return None,
        }
        Some(test)
    }

    fn consume<'s>(&self, text: &'s str) -> Option<&'s str> {
        if let Some(literal) = self.literal {
            return text.strip_prefix(literal);
        }
        let class = ClassRef {
            ascii: self.ascii,
            unicode: &self.unicode,
            negated: self.negated,
        };
        let bytes = if self.repeat {
            class.prefix_len(text)
        } else {
            text.chars()
                .next()
                .filter(|&c| class.contains(c))
                .map_or(0, char::len_utf8)
        };
        (bytes > 0 || self.optional).then_some(&text[bytes..])
    }
}

fn predicate(source: &str) -> Option<Vec<Test<'_>>> {
    // A grammar sequence normally needs whitespace. Accept adjacent
    // classes here too, without joining their bodies into a single class.
    let mut rest = source.trim();
    let mut tests = Vec::new();
    loop {
        let (first, tail) = rest.split_at_checked(1)?;
        let mut escaped = false;
        let n = match first {
            "`" => tail.find('`')?,
            "[" => tail.find(|ch: char| {
                if escaped {
                    escaped = false;
                    return false;
                }
                escaped = ch == '\\';
                ch == ']'
            })?,
            _ => return None,
        };
        let end = n + 2;
        let end = end + usize::from(rest[end..].starts_with(['*', '+', '?']));
        let atom = crate::try_parse_rule_expression(&rest[..end]).ok()?;
        rest = rest[end..].trim_start();
        tests.push(Test::compile(
            &atom,
            rest.is_empty() || rest.starts_with('|'),
        )?);
        if rest.is_empty() {
            return Some(tests);
        }
        if let Some(next) = rest.strip_prefix('|') {
            rest = next.trim_start();
        }
    }
}

impl Step<'_> {
    pub(super) fn accepts(&self, element: SyntaxElement<'_, '_>) -> bool {
        if let Some(value) = self.literal {
            return matches!(element.kind,SyntaxKind::Literal{value:v} if v==value);
        }
        element.origin.is_some_and(|id| {
            self.ids
                .binary_search(&(id.declaration.index(), id.index))
                .is_ok()
        })
    }
}

impl<'r> Pattern<'r> {
    pub(super) fn compile<'g>(
        grammar: &Grammar<'g>,
        selector: &'r str,
        role: &'r str,
        literals: &mut Option<BTreeSet<&'g str>>,
    ) -> Result<Self, SelectorErrorKind> {
        let invalid = || SelectorErrorKind::InvalidLine(selector.into());
        let mut steps = Vec::new();
        let mut rest = selector;
        let mut descendant = false;
        let mut tests = Vec::new();
        loop {
            let end = if let Some(tail) = rest.strip_prefix('`') {
                tail.find('`').ok_or_else(invalid)? + 2
            } else {
                rest.find(char::is_whitespace).unwrap_or(rest.len())
            };
            let target = &rest[..end];
            if target.is_empty() {
                return Err(invalid());
            }
            let mut builder = Builder::default();
            builder.basic(grammar, target, role, literals)?;
            let binding = builder
                .branches
                .values()
                .find_map(|b| b.bindings.keys().next().copied());
            let ids = builder
                .branches
                .keys()
                .map(|id| (id.declaration.index(), id.index))
                .collect();
            steps.push(Step {
                ids: Rows::Owned(ids),
                literal: builder.literals.keys().next().copied(),
                binding,
                descendant,
            });
            rest = rest[end..].trim_start();
            if rest.is_empty() {
                break;
            }
            let (op, tail) = rest.split_once(char::is_whitespace).ok_or_else(invalid)?;
            rest = tail.trim_start();
            match op {
                "if" => {
                    tests = predicate(rest).ok_or_else(invalid)?;
                    break;
                }
                ">" => descendant = false,
                ">>" => descendant = true,
                _ => return Err(invalid()),
            }
        }
        for pair in steps.windows(2) {
            if !reachable(grammar, &pair[0], &pair[1]) {
                return Err(SelectorErrorKind::NoMatch(selector.into()));
            }
        }
        Ok(Self {
            steps: Rows::Owned(steps),
            tests: Rows::Owned(tests),
            role,
        })
    }

    fn test(&self, text: &str) -> bool {
        if self.tests.is_empty() {
            return true;
        }
        let mut remaining = Some(text);
        for test in self.tests.iter() {
            remaining = remaining.and_then(|s| test.consume(s));
            if test.last {
                if remaining == Some("") {
                    return true;
                }
                remaining = Some(text);
            }
        }
        false
    }

    pub(super) fn binding(&self) -> Option<&'r str> {
        self.steps.last().unwrap().binding
    }

    // Match contiguous groups right-to-left. A descendant separator
    // permits skipping ancestors until the entire preceding group fits.
    // Do not commit to the first matching node of a partial group.
    pub(super) fn matches<'g, 's>(
        &self,
        parents: &[impl Parent<'g, 's>],
        item: SyntaxElement<'g, 's>,
        anchored: bool,
    ) -> bool {
        let mut end = parents.len();
        if let Some(binding) = self.binding() {
            if item.binding_name != Some(binding) || end == 0 {
                return false;
            }
            end -= 1;
        }
        let mut steps = &*self.steps;
        let mut skip = false;
        while !steps.is_empty() {
            let start = steps.iter().rposition(|s| s.descendant).unwrap_or(0);
            let group = &steps[start..];
            loop {
                if end + 1 < group.len() {
                    return false;
                }
                let first = end + 1 - group.len();
                if (!anchored || start != 0 || first == 0)
                    && group.iter().enumerate().all(|(i, step)| {
                        let pos = first + i;
                        step.accepts(parents.get(pos).copied().map(Parent::item).unwrap_or(item))
                            && step.binding.is_none_or(|b| {
                                parents
                                    .get(pos + 1)
                                    .copied()
                                    .map(Parent::item)
                                    .unwrap_or(item)
                                    .binding_name
                                    == Some(b)
                            })
                    })
                {
                    if start == 0 {
                        return self.test(item.text);
                    }
                    if first == 0 {
                        return false;
                    }
                    end = first - 1;
                    break;
                }
                if !skip || end == 0 {
                    return false;
                }
                end -= 1;
            }
            skip = true;
            steps = &steps[..start];
        }
        false
    }
}

fn is_trivia_target(grammar: &Grammar<'_>, to: &Step<'_>) -> bool {
    let TriviaPolicy::Rule(name) = grammar.trivia_policy() else {
        return false;
    };
    grammar.effective_rule(name).is_some_and(|rule| {
        grammar
            .alternative_ids(rule.id)
            .any(|id| to.ids.contains(&(id.declaration.index(), id.index)))
    })
}

// Follow only calls capable of contributing syntax. An argument or
// a collapsing rule may contribute children directly. Validation is
// conservative where retention depends on the winning input.
fn reachable(grammar: &Grammar<'_>, from: &Step<'_>, to: &Step<'_>) -> bool {
    use RuleExpression::*;
    // Skips use the active grammar, even inside an inherited rule. Each
    // skipped piece is an unbound leaf with the trivia branch's origin.
    let implicit = to.binding.is_none() && is_trivia_target(grammar, to);
    let mut pending = Vec::new();
    let mut seen = BTreeSet::new();
    for &(decl, i) in from.ids.iter() {
        let Some((author, rule)) = grammar.declaration_source(crate::DeclarationId(decl)) else {
            continue;
        };
        if rule.shape == RuleShape::Token {
            continue;
        }
        if let Some(branch) = rule.expression.alternatives().get(i) {
            if implicit && from.binding.is_none() && !rule.trivia.raw_body() {
                return true;
            }
            pending.push((branch, from.binding, author));
        }
    }
    while let Some((expr, binding, author)) = pending.pop() {
        match expr {
            Named { name, inner } if binding.is_none_or(|b| b == *name) => {
                pending.push((inner, None, author))
            }
            Choice(items) | Sequence(items) => {
                pending.extend(items.iter().map(|e| (e, binding, author)))
            }
            Optional(e) | OneOrMore(e) | ZeroOrMore(e) | Cut(e) | Transform { input: e, .. } => {
                pending.push((e, binding, author))
            }
            Alternative { inner, .. } => pending.push((inner, binding, author)),
            Nest { body, open, close } => {
                if binding.is_none() && to.literal.is_some_and(|s| s == *open || s == *close) {
                    return true;
                }
                pending.push((body, binding, author));
            }
            _ if binding.is_some() => {}
            Literal(s) | AsciiCaselessLiteral(s) if to.literal == Some(s) => return true,
            Rule(_) | Super(_) | Apply { .. } => {
                use crate::grammar::program::Call;
                let Some((scope, slot)) =
                    Call::bind(author, expr).and_then(|call| call.target(grammar, author))
                else {
                    // A formal parameter can stand for caller-supplied syntax.
                    return true;
                };
                let Some(rule) = scope.effective_rule_by_id(slot) else {
                    continue;
                };
                // Even a raw body can call a rule that skips leading
                // trivia. The gap belongs to the caller, before the child.
                if implicit && from.binding.is_none() && rule.rule.trivia != crate::TriviaMode::Raw
                {
                    return true;
                }
                if let Apply { args, .. } = expr
                    && rule.rule.shape != RuleShape::Token
                {
                    pending.extend(args.iter().map(|e| (e, None, author)));
                }
                for (id, branch) in scope
                    .alternative_ids(rule.id)
                    .zip(rule.rule.expression.alternatives())
                {
                    if to.ids.contains(&(id.declaration.index(), id.index)) {
                        return true;
                    }
                    let (owner, decl) = grammar.declaration_source(id.declaration).unwrap();
                    let transparent = rule.rule.shape == RuleShape::Collapse
                        || ((rule.rule.shape == RuleShape::Inline || !rule.rule.params.is_empty())
                            && branch.alternative_name().is_none()
                            && decl.action.is_none()
                            && decl.annotations.is_empty());
                    if rule.rule.shape != RuleShape::Token
                        && (to.descendant || transparent)
                        && seen.insert(id)
                    {
                        if implicit && !rule.rule.trivia.raw_body() {
                            return true;
                        }
                        pending.push((branch, None, owner));
                    }
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(feature = "generated")]
impl Pattern<'static> {
    /// Borrow static tables emitted by the selector compiler.
    pub const fn fixed(
        steps: &'static [Step<'static>],
        tests: &'static [Test<'static>],
        role: &'static str,
    ) -> Self {
        Self {
            steps: Rows::Borrowed(steps),
            tests: Rows::Borrowed(tests),
            role,
        }
    }
}

#[cfg(feature = "generated")]
impl Step<'static> {
    /// Borrow static tables emitted by the selector compiler.
    pub const fn fixed(
        ids: &'static [(usize, usize)],
        literal: Option<&'static str>,
        binding: Option<&'static str>,
        descendant: bool,
    ) -> Self {
        Self {
            ids: Rows::Borrowed(ids),
            literal,
            binding,
            descendant,
        }
    }
}

#[cfg(feature = "generated")]
impl Test<'static> {
    /// Borrow static tables emitted by the selector compiler.
    pub const fn fixed(
        literal: Option<&'static str>,
        ascii: u128,
        unicode: &'static [(char, char)],
        negated: bool,
        repeat: bool,
        optional: bool,
        last: bool,
    ) -> Self {
        Self {
            literal,
            ascii,
            unicode: Rows::Borrowed(unicode),
            negated,
            repeat,
            optional,
            last,
        }
    }
}

#[cfg(feature = "codegen")]
impl Pattern<'_> {
    pub(super) fn emit(&self, out: &mut String) {
        use core::fmt::Write;
        out.push_str("{ static STEPS: &[::arbeto::__generated::SelectorStep<'static>] = &[");
        for s in self.steps.iter() {
            writeln!(
                out,
                "::arbeto::__generated::SelectorStep::fixed(&{:?},{:?},{:?},{}),",
                s.ids.as_ref(),
                s.literal,
                s.binding,
                s.descendant
            )
            .unwrap();
        }
        out.push_str("]; static TESTS: &[::arbeto::__generated::Test<'static>] = &[");
        for t in self.tests.iter() {
            writeln!(
                out,
                "::arbeto::__generated::Test::fixed({:?},{},&{:?},{},{},{},{}),",
                t.literal,
                t.ascii,
                t.unicode.as_ref(),
                t.negated,
                t.repeat,
                t.optional,
                t.last
            )
            .unwrap();
        }
        writeln!(
            out,
            "]; ::arbeto::__generated::Pattern::fixed(STEPS, TESTS, {:?}) }},",
            self.role
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests;
