//! Bind tool-specific roles to retained syntax once per grammar composition.
//! Grammar and syntax stay read-only. The consumer defines the vocabulary.

mod pattern;
pub use pattern::Pattern;
#[cfg(feature = "generated")]
pub use pattern::{Step, Test};

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};

use crate::{
    AlternativeId, Grammar, RuleExpression, RuleShape, Span, SyntaxElement, SyntaxKind, SyntaxNode,
    TriviaPolicy,
};

/// A selector file failed to compile. Locations refer to the supplying layer.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct SelectorError {
    /// Zero-based index in the supplied `files` slice.
    pub file_index: usize,
    /// Grammar layer that supplied the file, empty for a headerless grammar.
    pub layer: String,
    /// Tool name supplied to [`Selectors::compile`].
    pub tool: String,
    /// One-based line number in the selector file.
    pub line: usize,
    /// What failed on this line.
    pub kind: SelectorErrorKind,
}

/// Reason a selector could not be applied, with the offending text.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SelectorErrorKind {
    /// A line did not contain a selector and one `@role`.
    InvalidLine(String),
    /// The role was rejected by the tool.
    UnknownRole(String),
    /// A qualified selector named a grammar outside the active composition.
    UnknownGrammar(String),
    /// The target rule was absent from the selected grammar.
    UnknownRule(String),
    /// An inline target has no retained syntax to select.
    InlineRule(String),
    /// No alternative, binding or literal matched the selector.
    NoMatch(String),
}

impl core::fmt::Display for SelectorErrorKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidLine(line) => write!(f, "expected SELECTOR @role, got {line:?}"),
            Self::UnknownRole(role) => write!(f, "unknown role @{role}"),
            Self::UnknownGrammar(layer) => write!(f, "unknown grammar {layer:?}"),
            Self::UnknownRule(name) => write!(f, "unknown rule {name:?}"),
            Self::InlineRule(name) => write!(f, "{name} is inline, select retained syntax"),
            Self::NoMatch(selector) => {
                write!(
                    f,
                    "no matching alternative, binding or literal for {selector:?}"
                )
            }
        }
    }
}

impl core::fmt::Display for SelectorError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if !self.layer.is_empty() {
            write!(f, "{}/", self.layer)?;
        }
        write!(f, "{}.arbeto:{}: {}", self.tool, self.line, self.kind)
    }
}

impl core::error::Error for SelectorError {}

/// Look up tool-specific roles by grammar alternative, incoming binding or literal.
///
/// Write `[grammar.]rule[#alternative][:binding] @role` or a backtick-quoted
/// literal followed by its role, such as `` `&&` @operator ``.
/// Blank lines and lines starting with `//` are ignored. A grammar prefix
/// selects that ancestor's view of the rule, even under an override.
/// Bindings refer to the selected branch's own expression. To target a
/// parameterized helper, give it a label or bind its call in the caller.
/// For the grammar's trivia rule, `trivia#comment` can also select a
/// direct call to `comment` in `rule trivia raw = space | comment`.
/// An explicit `#comment` label takes precedence over that shorthand.
///
/// Literal selectors use the grammar spelling of a [`SyntaxKind::Literal`].
/// For example, `` `if` @keyword `` selects both `` k`if` `` and `` i`if` ``,
/// even when the latter matches `IF`. An incoming binding takes precedence.
/// Compilation checks for the spelling in effective rules, including
/// declarations still called via `super` or `local`. Literals hidden inside
/// a `token` or lookahead do not count. Select the named token itself.
///
/// ## Context and spelling
///
/// Use `>` for a retained child and `>>` for a descendant. A binding
/// before an edge constrains the route through that child. A final binding
/// colors the bound node and captures it for a match on the first step.
/// A final rule starts its own match. Compilation checks each step and
/// rejects unreachable edges where the grammar proves them impossible.
/// Skipped trivia participates too. For example, `method >> trivia#comment`
/// matches comments inside a method when the grammar defines that branch.
/// Dynamic arguments, collapsed wrappers and lexical calls may admit
/// paths whose presence can only be established at run time.
///
/// `if` tests the complete spelling, without trivia skipping or keyword
/// boundaries. Use literal and character-class sequences separated by
/// `|`. A final class may take `?`, `*` or `+`. Each alternative scans
/// forward without backtracking. Among matching paths and guards the last
/// assignment wins. Binding roles still precede node roles, and plain
/// assignments supply defaults within each category. A dialect's plain
/// `name @variable` leaves an inherited ``name if `self` @builtin`` in
/// effect. Repeat the guard in the dialect to override it.
///
/// ```rust
/// use arbeto::{Grammar, Selectors};
/// let grammar = Grammar::compile("
///     rule function = name:word `(` parameters `)`
///     rule parameters = param:word (`,` param:word)*
///     rule word lexical token = [a-z]+
/// ")?;
/// let query = Selectors::highlights(&grammar, &[("", "
///     function @definition.function
///     function:name @name
///     function > parameters:param @parameter
///     word if `self` | `super` @variable.builtin
/// ")])?;
/// let tree = grammar.parser().parse("function", "add(self,x)", 0)?;
/// let mut matches = query.matches(tree.root());
/// let function = matches.next().unwrap();
/// assert_eq!(function.capture("parameter").unwrap().text(), "self");
/// assert_eq!(matches.next().unwrap().role, "variable.builtin");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Compile once per grammar. Alternative IDs only have meaning in the
/// composition that produced them. Rebuild the selectors when it changes.
#[derive(Clone, Default)]
pub struct Selectors<'r> {
    patterns: Rows<'r, Pattern<'r>>,
    branches: Rows<'r, Branch<'r>>,
    bindings: Rows<'r, (&'r str, &'r str)>,
    literals: Rows<'r, (&'r str, &'r str)>,
    fallback: Option<fn(SyntaxElement<'_, '_>) -> Option<&'r str>>,
}

// Unlike Cow<[T]>, this read-only representation stays covariant in T.
// Clients can shorten the role lifetime to the duration of a traversal.
#[derive(Clone)]
enum Rows<'r, T> {
    Owned(Vec<T>),
    Borrowed(&'r [T]),
}

impl<T> Default for Rows<'_, T> {
    fn default() -> Self {
        Self::Borrowed(&[])
    }
}

impl<T> core::ops::Deref for Rows<'_, T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::Owned(rows) => rows,
            Self::Borrowed(rows) => rows,
        }
    }
}

// Both backends search the same sorted rows. A build script freezes
// these into static slices, while runtime compilation owns the rows.
#[derive(Clone)]
pub struct Branch<'r> {
    id: AlternativeId,
    node: Option<&'r str>,
    bindings: core::ops::Range<usize>,
}

#[derive(Default)]
struct Builder<'r> {
    patterns: Vec<Pattern<'r>>,
    branches: BTreeMap<AlternativeId, Roles<'r>>,
    literals: BTreeMap<&'r str, &'r str>,
}

fn lookup<'r>(rows: &[(&str, &'r str)], name: &str) -> Option<&'r str> {
    rows.binary_search_by(|(key, _)| key.cmp(&name))
        .ok()
        .map(|i| rows[i].1)
}

#[derive(Default)]
struct Roles<'r> {
    node: Option<&'r str>,
    bindings: BTreeMap<&'r str, &'r str>,
}

/// One node selected by [`Selectors::matches`] and its local captures.
#[derive(Clone, Copy)]
pub struct SelectorMatch<'q, 'r, 'a, 'g, 's> {
    /// Role assigned to the node, without the leading `@`.
    pub role: &'r str,
    /// The matched subtree, including its original source span.
    pub node: SyntaxNode<'a, 'g, 's>,
    bindings: &'q [(&'r str, &'r str)],
    patterns: &'q [Pattern<'r>],
}

impl core::fmt::Debug for SelectorMatch<'_, '_, '_, '_, '_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SelectorMatch")
            .field("role", &self.role)
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

impl<'r, 'a, 'g, 's> SelectorMatch<'_, 'r, 'a, 'g, 's> {
    /// Selected bindings in source order. A path beginning at the matched
    /// node can capture a binding on a descendant.
    /// Repeated bindings yield one capture per occurrence. Absent bindings
    /// yield none. A child's own node role belongs to a separate match.
    pub fn captures(self) -> impl Iterator<Item = (&'r str, SyntaxNode<'a, 'g, 's>)> {
        let mut children = self.node.children();
        let mut all = self.node.walk().skip(1);
        let root = self.node.element();
        let deep = self
            .patterns
            .iter()
            .any(|p| p.binding().is_some() && p.steps.len() > 1 && p.steps[0].accepts(root));
        let mut parents = Vec::new();
        if deep {
            parents.push(self.node);
        }
        core::iter::from_fn(move || {
            loop {
                let child = if deep { all.next()? } else { children.next()? };
                let item = child.element();
                let path = if deep {
                    pop_closed(&mut parents, child);
                    &parents[..]
                } else {
                    core::slice::from_ref(&self.node)
                };
                let role = self
                    .patterns
                    .iter()
                    .rev()
                    .find(|p| p.binding().is_some() && p.matches(path, item, true))
                    .map(|p| p.role)
                    .or_else(|| {
                        if path.len() == 1 {
                            lookup(self.bindings, item.binding_name?)
                        } else {
                            None
                        }
                    });
                if deep && child.subtree_len() > 1 {
                    parents.push(child);
                }
                if let Some(role) = role {
                    return Some((role, child));
                }
            }
        })
    }

    /// First capture with this role, omitting the leading `@`.
    #[must_use]
    pub fn capture(self, role: &str) -> Option<SyntaxNode<'a, 'g, 's>> {
        self.captures()
            .find_map(|(name, node)| (name == role).then_some(node))
    }
}

impl<'r> Selectors<'r> {
    /// Compile highlighting files whose scopes are dot-separated names.
    /// See [`Self::compile`] for file ordering and layer names.
    ///
    /// ```
    /// use arbeto::{Grammar, Selectors};
    ///
    /// let grammar = Grammar::compile("
    ///     rule branch = k`if` name
    ///     rule word-char raw = [a-z0-9_]
    ///     rule name lexical token = [a-z]+
    /// ")?;
    /// let rules = Selectors::highlights(&grammar, &[("", "
    ///     `if` @keyword
    ///     name @variable
    /// ")])?;
    /// let parsed = grammar.parser().parse("branch", "if ready", 0)?;
    /// let roles: Vec<_> = rules.matches(parsed.root()).map(|m| m.role).collect();
    /// assert_eq!(roles, ["keyword", "variable"]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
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
    /// Use `""` for a headerless grammar. Layers outside the active
    /// composition are ignored. The tool name
    /// identifies the file in errors. The predicate validates each role.
    ///
    /// Files apply in grammar inheritance order, then in input order within
    /// each layer. Later assignments replace only the addressed branch or
    /// binding. A stale selector in any active file fails compilation.
    pub fn compile(
        grammar: &Grammar<'_>,
        tool: &str,
        files: &[(&str, &'r str)],
        accepts: impl Fn(&str) -> bool,
    ) -> Result<Self, SelectorError> {
        let mut rules = Builder::default();
        let mut literals = None;
        for layer in grammar.inheritance_chain() {
            let name = layer.name().unwrap_or_default();
            for (file_index, &(file_layer, source)) in files.iter().enumerate() {
                if file_layer != name {
                    continue;
                }
                for (i, line) in source.lines().enumerate() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with("//") {
                        continue;
                    }
                    rules
                        .assign(grammar, line, &accepts, &mut literals)
                        .map_err(|kind| SelectorError {
                            file_index,
                            layer: name.into(),
                            tool: tool.into(),
                            line: i + 1,
                            kind,
                        })?;
                }
            }
        }
        let mut bindings = Vec::new();
        let mut branches = Vec::with_capacity(rules.branches.len());
        for (id, roles) in rules.branches {
            let start = bindings.len();
            bindings.extend(roles.bindings);
            branches.push(Branch {
                id,
                node: roles.node,
                bindings: start..bindings.len(),
            });
        }
        Ok(Self {
            patterns: Rows::Owned(rules.patterns),
            branches: Rows::Owned(branches),
            bindings: Rows::Owned(bindings),
            literals: Rows::Owned(rules.literals.into_iter().collect()),
            fallback: None,
        })
    }
}

impl<'r> Builder<'r> {
    fn assign<'g>(
        &mut self,
        grammar: &Grammar<'g>,
        line: &'r str,
        accepts: impl Fn(&str) -> bool,
        literals: &mut Option<BTreeSet<&'g str>>,
    ) -> Result<(), SelectorErrorKind> {
        use SelectorErrorKind::*;
        let Some((selector, role)) = line.rsplit_once(char::is_whitespace) else {
            return Err(InvalidLine(line.into()));
        };
        let selector = selector.trim_end();
        let Some(role) = role.strip_prefix('@').filter(|role| !role.is_empty()) else {
            return Err(InvalidLine(line.into()));
        };
        if !accepts(role) {
            return Err(UnknownRole(role.into()));
        }
        if selector.contains(char::is_whitespace)
            && !(selector.starts_with('`')
                && selector.ends_with('`')
                && selector.matches('`').count() == 2)
        {
            self.patterns
                .push(Pattern::compile(grammar, selector, role, literals)?);
            return Ok(());
        }
        self.basic(grammar, selector, role, literals)
    }

    fn basic<'g>(
        &mut self,
        grammar: &Grammar<'g>,
        selector: &'r str,
        role: &'r str,
        literals: &mut Option<BTreeSet<&'g str>>,
    ) -> Result<(), SelectorErrorKind> {
        use SelectorErrorKind::*;
        if let Some(tail) = selector.strip_prefix('`') {
            let Some(value) = tail.strip_suffix('`').filter(|v| !v.contains('`')) else {
                return Err(InvalidLine(selector.into()));
            };
            if !literals
                .get_or_insert_with(|| visible_literals(grammar))
                .contains(value)
            {
                return Err(NoMatch(selector.into()));
            }
            self.literals.insert(value, role);
            return Ok(());
        }
        if selector.contains(char::is_whitespace) {
            return Err(InvalidLine(selector.into()));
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
                .ok_or_else(|| UnknownGrammar(layer.into()))?;
            (ancestor, name)
        } else {
            (grammar, target)
        };
        let rule = scope
            .effective_rule(name)
            .ok_or_else(|| UnknownRule(name.into()))?;
        let branches = rule.rule.expression.alternatives();
        // Skipping emits one leaf per match of the trivia rule. Its origin
        // identifies the branch even though the helper itself is opaque.
        let trivia = binding.is_none() && scope.trivia_policy() == TriviaPolicy::Rule(name);
        let by_helper =
            trivia && label.is_some() && !branches.iter().any(|b| b.alternative_name() == label);
        let mut selected = false;
        for (id, branch) in scope.alternative_ids(rule.id).zip(branches) {
            let branch_name = match branch {
                RuleExpression::Rule(helper) if by_helper => Some(*helper),
                _ => branch.alternative_name(),
            };
            if label.is_some() && label != branch_name {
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
            let spliced = rule.rule.shape == RuleShape::Inline
                || (rule.rule.shape == RuleShape::Node && !rule.rule.params.is_empty());
            if spliced
                && !trivia
                && branch.alternative_name().is_none()
                && author.action.is_none()
                && author.annotations.is_empty()
            {
                return Err(InlineRule(target.into()));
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
            return Err(NoMatch(selector.into()));
        }
        Ok(())
    }
}

impl<'r> Selectors<'r> {
    /// Supply roles for otherwise unselected syntax, such as default
    /// trivia or identifiers recognized as builtins by the host.
    /// A matching selector or incoming binding always wins.
    #[must_use]
    pub fn with_fallback(mut self, fallback: fn(SyntaxElement<'_, '_>) -> Option<&'r str>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Find groups of related nodes in preorder, including `root` itself.
    ///
    /// A rule or literal selector starts a match. Binding selectors on the same branch
    /// supply [captures](SelectorMatch::captures) within it. Binding selectors
    /// alone and [fallback roles](Self::with_fallback) never start matches.
    /// Single-step queries borrow the tree without allocating. Paths keep
    /// a stack proportional to nesting depth during traversal or capture lookup.
    ///
    /// ```rust
    /// use arbeto::{Grammar, Selectors};
    ///
    /// let grammar = Grammar::compile("
    ///     rule function = `fn` name:word `(` (param:word (`,` param:word)*)? `)`
    ///     rule word token = [a-z]+
    /// ")?;
    /// let query = "
    ///     function @definition.function
    ///     function:name @name
    ///     function:param @parameter
    /// ";
    /// let selectors = Selectors::compile(&grammar, "query", &[("", query)], |_| true)?;
    /// let parsed = grammar.parser().parse("function", "fn add(x, y)", 0)?;
    /// let function = selectors.matches(parsed.root()).next().unwrap();
    /// assert_eq!(function.role, "definition.function");
    /// assert_eq!(function.capture("name").unwrap().text(), "add");
    /// let parameters: Vec<_> = function.captures()
    ///     .filter(|(role, _)| *role == "parameter")
    ///     .map(|(_, node)| node.text())
    ///     .collect();
    /// assert_eq!(parameters, ["x", "y"]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn matches<'q, 'a, 'g, 's>(
        &'q self,
        root: SyntaxNode<'a, 'g, 's>,
    ) -> impl Iterator<Item = SelectorMatch<'q, 'r, 'a, 'g, 's>> {
        self.select(root.walk())
    }

    /// Find nonempty matches overlapping an absolute byte window. Each
    /// match retains the whole node and all captures, even outside the
    /// window. See [`SyntaxNode::walk_in`] for traversal and boundary rules.
    pub fn matches_in<'q, 'a, 'g, 's>(
        &'q self,
        root: SyntaxNode<'a, 'g, 's>,
        window: Span,
    ) -> impl Iterator<Item = SelectorMatch<'q, 'r, 'a, 'g, 's>> {
        self.select(root.walk_in(window))
    }

    fn select<'q, 'a, 'g: 'a, 's>(
        &'q self,
        nodes: impl Iterator<Item = SyntaxNode<'a, 'g, 's>>,
    ) -> impl Iterator<Item = SelectorMatch<'q, 'r, 'a, 'g, 's>> {
        let contextual = self
            .patterns
            .iter()
            .any(|p| p.steps.len() > 1 && p.binding().is_none());
        let mut parents = Vec::new();
        nodes.filter_map(move |node| {
            let item = node.element();
            if contextual {
                pop_closed(&mut parents, node);
            }
            let role = self.node_role(&parents, item);
            if contextual && node.subtree_len() > 1 {
                parents.push(node);
            }
            let branch = item.origin.and_then(|id| self.branch(id));
            Some(SelectorMatch {
                role: role?,
                node,
                bindings: branch.map_or(&[][..], |b| &self.bindings[b.bindings.clone()]),
                patterns: &self.patterns,
            })
        })
    }

    fn branch(&self, id: AlternativeId) -> Option<&Branch<'r>> {
        let i = self.branches.binary_search_by_key(&id, |b| b.id).ok()?;
        Some(&self.branches[i])
    }

    /// Look up the role of a branch or literal without consulting its parent.
    pub fn get(&self, element: SyntaxElement<'_, '_>) -> Option<&'r str> {
        self.resolve(&[], element)
    }

    fn node_role<'g, 's>(
        &self,
        parents: &[impl Parent<'g, 's>],
        element: SyntaxElement<'g, 's>,
    ) -> Option<&'r str> {
        if let Some(pattern) = self
            .patterns
            .iter()
            .rev()
            .find(|p| p.binding().is_none() && p.matches(parents, element, false))
        {
            return Some(pattern.role);
        }
        match element.kind {
            SyntaxKind::Literal { value } => lookup(&self.literals, value),
            _ => element.origin.and_then(|id| self.branch(id)?.node),
        }
    }

    pub(crate) fn resolve<'g, 's>(
        &self,
        parents: &[SyntaxElement<'g, 's>],
        item: SyntaxElement<'g, 's>,
    ) -> Option<&'r str> {
        if let Some(name) = item.binding_name
            && let Some(parent) = parents.last()
        {
            if let Some(pattern) = self
                .patterns
                .iter()
                .rev()
                .find(|p| p.binding() == Some(name) && p.matches(parents, item, false))
            {
                return Some(pattern.role);
            }
            if let Some(role) = parent
                .origin
                .and_then(|id| self.branch(id))
                .and_then(|r| lookup(&self.bindings[r.bindings.clone()], name))
            {
                return Some(role);
            }
        }
        self.node_role(parents, item)
            .or_else(|| self.fallback?(item))
    }

    /// Look up a role with just one parent. Use a tree traversal for longer paths.
    pub fn child<'g, 's>(
        &self,
        parent: SyntaxElement<'g, 's>,
        child: SyntaxElement<'g, 's>,
    ) -> Option<&'r str> {
        self.resolve(&[parent], child)
    }
}

// Retained queries use node extents. Highlighting can also consume
// streamed elements, where the caller already tracks open parents.
trait Parent<'g, 's>: Copy {
    fn item(self) -> SyntaxElement<'g, 's>;
}
impl<'g, 's> Parent<'g, 's> for SyntaxElement<'g, 's> {
    fn item(self) -> SyntaxElement<'g, 's> {
        self
    }
}
impl<'g, 's> Parent<'g, 's> for SyntaxNode<'_, 'g, 's> {
    fn item(self) -> SyntaxElement<'g, 's> {
        self.element()
    }
}

fn pop_closed<'a, 'g, 's>(parents: &mut Vec<SyntaxNode<'a, 'g, 's>>, next: SyntaxNode<'a, 'g, 's>) {
    while parents.last().is_some_and(|p| !p.encloses(next)) {
        parents.pop();
    }
}

/// A generated branch with sorted binding roles.
#[cfg(feature = "generated")]
pub const fn branch(
    declaration: usize,
    index: usize,
    node: Option<&'static str>,
    bindings: core::ops::Range<usize>,
) -> Branch<'static> {
    Branch {
        id: AlternativeId {
            declaration: crate::DeclarationId(declaration),
            index,
        },
        node,
        bindings,
    }
}

/// Assemble sorted role tables from a generated module.
#[cfg(feature = "generated")]
pub const fn selectors(
    patterns: &'static [Pattern<'static>],
    branches: &'static [Branch<'static>],
    bindings: &'static [(&'static str, &'static str)],
    literals: &'static [(&'static str, &'static str)],
) -> Selectors<'static> {
    Selectors {
        patterns: Rows::Borrowed(patterns),
        branches: Rows::Borrowed(branches),
        bindings: Rows::Borrowed(bindings),
        literals: Rows::Borrowed(literals),
        fallback: None,
    }
}

/// Emit a module defining `pub static SELECTORS: ::arbeto::Selectors<'static>`.
/// Use the same grammar composition for the parser and selectors. Lookup
/// needs neither a runtime grammar nor allocation for the tables.
///
/// Compile files with [`Selectors::highlights`] or [`Selectors::compile`].
/// Add [`Selectors::with_fallback`] in the target crate after generation.
/// Use `SELECTORS.clone().with_fallback(...)` to borrow the static rows.
/// A build script's function pointer cannot be serialized.
///
/// ```rust
/// use arbeto::{Grammar, Selectors, codegen};
/// let grammar = Grammar::compile("
///     rule sum = number `+` number
///     rule number lexical token = [0-9]+
/// ")?;
/// let scopes = Selectors::highlights(&grammar, &[("", "
///     number @constant.numeric
///     `+` @operator
/// ")])?;
/// let module = codegen::selectors(&scopes)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[cfg(feature = "codegen")]
pub fn emit(selectors: &Selectors<'_>) -> Result<String, crate::codegen::GenerateError> {
    use core::fmt::Write;
    if selectors.fallback.is_some() {
        return Err(crate::codegen::GenerateError::SelectorFallback);
    }
    let mut output = String::from(
        r#"/// Roles for the generated grammar.
#[allow(dead_code, reason = "some targets use only the generated parser")]
pub static SELECTORS: ::arbeto::Selectors<'static> = { static PATTERNS: &[::arbeto::__generated::Pattern<'static>] = &[
"#,
    );
    for pattern in selectors.patterns.iter() {
        pattern.emit(&mut output);
    }
    output.push_str("]; ::arbeto::__generated::selectors(PATTERNS, &[");
    for branch in selectors.branches.iter() {
        writeln!(
            output,
            "    ::arbeto::__generated::branch({}, {}, {:?}, {:?}),",
            branch.id.declaration.index(),
            branch.id.index,
            branch.node,
            branch.bindings
        )
        .unwrap();
    }
    writeln!(
        output,
        "], &{:?}, &{:?}) }};",
        selectors.bindings.as_ref(),
        selectors.literals.as_ref()
    )
    .unwrap();
    Ok(output)
}

// The symbol table includes shadowed declarations and token internals.
// Follow the linked calls once per selector compilation, on the first
// literal selector. Any effective, parameterless rule can be an entry.
fn visible_literals<'g>(grammar: &Grammar<'g>) -> BTreeSet<&'g str> {
    use crate::grammar::program::{Guard, Op, Terminal};

    let mut literals = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut pending: Vec<_> = grammar
        .rules()
        .filter(|rule| rule.params.is_empty())
        .filter_map(|rule| grammar.resolve_rule(rule.name))
        .collect();
    while let Some(target) = pending.pop() {
        if target.rule.shape == RuleShape::Token || !seen.insert(target.id) {
            continue;
        }
        let (program, def) = target.program();
        let mut author = target.owner;
        let mut predicates = 0;
        let mut body = def.body.clone();
        while let Some(pc) = body.next() {
            let op = program.op(pc);
            let call = match op {
                Op::Try(Guard::Positive | Guard::Negative(_)) => {
                    predicates += 1;
                    continue;
                }
                Op::Test(_) | Op::KeywordBoundary(_) => {
                    predicates -= 1;
                    continue;
                }
                _ if predicates != 0 => continue,
                Op::Branch(depth) => {
                    author = target.owner.author(depth);
                    continue;
                }
                Op::Match(index) => {
                    if let Terminal::Literal(text) | Terminal::Caseless(text) =
                        program.terminal(index).0
                    {
                        literals.insert(text);
                    }
                    continue;
                }
                Op::Apply(index) => program.application(index).call,
                Op::Call(call) | Op::TryCall { call, .. } => call,
                _ => continue,
            };
            if let Some((scope, slot)) = call.target(grammar, author)
                && let Some(child) = scope.resolve_call(slot)
            {
                if child.rule.shape == RuleShape::Token {
                    // The argument instructions follow the call in the caller.
                    if let Op::Apply(index) = op {
                        body.start = program.application(index).end;
                    }
                } else if !seen.contains(&child.id) {
                    pending.push(child);
                }
            }
        }
    }
    literals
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
        Optional(e)
        | OneOrMore(e)
        | ZeroOrMore(e)
        | Cut(e)
        | Nest { body: e, .. }
        | Transform { input: e, .. } => binds(e, binding),
        Alternative { inner, .. } => binds(inner, binding),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_grammar_source;
    use alloc::format;

    #[test]
    fn literal_roles_follow_grammar_spelling_and_yield_to_bindings() {
        let grammar = Grammar::compile(
            "
            grammar base
            rule expr = k`if` i`then` `&&` op:`&&` `:#.` `two words` hidden
            rule word-char raw = [a-z]
            rule hidden token = `&&`
            end
        ",
        )
        .unwrap();
        let file = "
            `if` @keyword
            `then` @keyword
            `&&` @punctuation
            `:#.` @punctuation
            `two words` @text
            expr:op @special
        ";
        let roles = Selectors::highlights(&grammar, &[("base", file), ("base", "`&&` @operator")])
            .unwrap()
            .with_fallback(|_| Some("other"));
        let tree = grammar
            .parser()
            .parse("expr", "if THEN && && :#. two words &&", 0)
            .unwrap();
        let hits: alloc::vec::Vec<_> = roles
            .matches(tree.root())
            .map(|hit| (hit.node.text(), hit.role))
            .collect();
        assert_eq!(
            hits,
            [
                ("if", "keyword"),
                ("THEN", "keyword"),
                ("&&", "operator"),
                ("&&", "operator"),
                (":#.", "punctuation"),
                ("two words", "text"),
            ]
        );
        let expr = tree.matched().unwrap();
        let op = expr.child_by_binding("op").unwrap();
        assert_eq!(roles.child(expr.element(), op.element()), Some("special"));
        assert_eq!(
            roles.get(expr.find_rule("hidden").unwrap().element()),
            Some("other")
        );
    }

    #[test]
    fn literal_selectors_follow_visible_declarations_after_composition() {
        let grammar = Grammar::compose(
            parse_grammar_source(
                "
            grammar base
            rule kw = `old`
            rule helper local = `local`
            rule retained = helper
            rule parent = `inherited`
            end
        ",
            ),
            [parse_grammar_source(
                "
            grammar dialect extends base
            rule kw := `new`
            rule helper := `changed`
            rule parent := super.parent | `another`
            rule hidden token = `inside`
            rule guard = !`probe` [a]
            rule wrap<x> token = x
            rule arg = wrap<`opaque`>
            end
        ",
            )],
        )
        .unwrap();
        for text in ["old", "inside", "probe", "opaque"] {
            let file = format!("`{text}` @keyword");
            let err = Selectors::highlights(&grammar, &[("base", &file)])
                .err()
                .unwrap();
            assert!(matches!(err.kind, SelectorErrorKind::NoMatch(_)), "{text}");
        }
        for (rule, text) in [
            ("kw", "new"),
            ("retained", "local"),
            ("parent", "inherited"),
        ] {
            let file = format!("`{text}` @keyword");
            let selectors = Selectors::highlights(&grammar, &[("dialect", &file)]).unwrap();
            let tree = grammar.parser().parse(rule, text, 0).unwrap();
            assert_eq!(selectors.matches(tree.root()).count(), 1);
        }
    }

    #[test]
    fn literal_selectors_validate_spelling_and_quoting() {
        let grammar = Grammar::compile("rule item = [a] `x`").unwrap();
        for selector in ["`a`", "`item`", "`x", "`x` `x`", "`x` extra"] {
            let query = format!("// test\n{selector} @keyword");
            let err = Selectors::highlights(&grammar, &[("", &query)])
                .err()
                .unwrap();
            assert_eq!(err.line, 2);
            if matches!(selector, "`a`" | "`item`") {
                assert_eq!(err.kind, SelectorErrorKind::NoMatch(selector.into()));
            } else {
                assert!(matches!(err.kind, SelectorErrorKind::InvalidLine(_)));
            }
        }
    }

    #[test]
    fn selectors_reach_bindings_inside_nesting_delimiters() {
        let grammar = Grammar::compile(
            "
            rule list = nest(`[`, item:word (`,` item:word)*, `]`)
            rule word token = [a-z]+
        ",
        )
        .unwrap();
        let selectors = Selectors::highlights(&grammar, &[("", "list:item @value")]).unwrap();
        assert_eq!(
            crate::highlight::render(&grammar, "list", "[oak, elm]", &selectors).unwrap(),
            "1..4 value \"oak\"\n6..9 value \"elm\"\n"
        );
    }

    #[test]
    fn matches_group_direct_bindings_even_when_children_match_in_turn() {
        let grammar = Grammar::compile(
            "
            rule call = name:word `(` (arg:call (sep:`,` arg:call)*)? `)`
            rule word token = [a-z]+
        ",
        )
        .unwrap();
        let query = "
            call @call
            call:arg @argument
            call:sep @separator
            word @identifier
        ";
        let selectors = Selectors::compile(&grammar, "query", &[("", query)], |_| true).unwrap();
        let parsed = grammar.parser().parse("call", "f(a(), b())", 20).unwrap();
        let mut matches = selectors.matches(parsed.root());
        let outer = matches.next().unwrap();
        assert_eq!(outer.node.span(), crate::Span::new(20, 31));
        assert!(outer.capture("identifier").is_none());
        let first = outer.capture("argument").unwrap();
        assert_eq!(first.span(), crate::Span::new(22, 25));
        assert!(
            outer
                .captures()
                .map(|(role, node)| (role, node.text()))
                .eq([("argument", "a()"), ("separator", ","), ("argument", "b()")])
        );
        assert!(matches.map(|m| (m.role, m.node.text())).eq([
            ("identifier", "f"),
            ("call", "a()"),
            ("identifier", "a"),
            ("call", "b()"),
            ("identifier", "b"),
        ]));
        let mut nested = selectors.matches(first);
        assert_eq!(nested.next().unwrap().captures().count(), 0);
        assert_eq!(nested.next().unwrap().node.text(), "a");
        assert!(nested.next().is_none());
    }

    #[test]
    fn only_explicit_node_roles_start_matches() {
        let grammar = Grammar::compile("rule item = name:[a-z] #named | [!] #other").unwrap();
        let query = "item#other @other\nitem:name @name";
        let selectors = Selectors::compile(&grammar, "query", &[("", query)], |_| true)
            .unwrap()
            .with_fallback(|_| Some("fallback"));
        let named = grammar.parser().parse("item", "a", 0).unwrap();
        assert!(selectors.matches(named.root()).next().is_none());
        let other = grammar.parser().parse("item", "!", 0).unwrap();
        assert!(
            selectors
                .matches(other.root())
                .map(|m| m.role)
                .eq(["other"])
        );
    }

    #[test]
    fn all_files_in_an_active_layer_are_checked_and_applied_in_order() {
        let grammar = Grammar::compile("rule key = [a-z]+").unwrap();
        let mut files = [("other", "ignored"), ("", "key @old"), ("", "key @new")];
        let rules = Selectors::highlights(&grammar, &files).unwrap();
        let tree = grammar.parser().parse("key", "oak", 0).unwrap();
        assert_eq!(rules.get(tree.matched().unwrap().element()), Some("new"));
        files[2].1 = "// comment\ntypo @new";
        let error = Selectors::highlights(&grammar, &files).err().unwrap();
        assert_eq!(error.file_index, 2);
        assert_eq!(error.line, 2);
        assert_eq!(error.kind, SelectorErrorKind::UnknownRule("typo".into()));
        assert_eq!(
            format!("{error}"),
            "highlight.arbeto:2: unknown rule \"typo\""
        );
    }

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
    fn selectors_require_a_retained_parameterized_branch() {
        let g = Grammar::compile(
            "
            rule call = arg:wrap<name>
            rule wrap<t> = arg:t
            rule name token = [a-z]+
        ",
        )
        .unwrap();
        let error = Selectors::highlights(&g, &[("", "wrap:arg @value")])
            .err()
            .unwrap();
        assert_eq!(error.kind, SelectorErrorKind::InlineRule("wrap".into()));
        let rules = Selectors::highlights(&g, &[("", "call:arg @value")]).unwrap();
        let parsed = g.parser().parse("call", "oak", 0).unwrap();
        let call = parsed.matched().unwrap();
        let child = call.child_by_binding("arg").unwrap();
        assert_eq!(rules.child(call.element(), child.element()), Some("value"));
    }

    #[test]
    fn trivia_helper_shorthand_is_local_to_the_active_policy() {
        let grammar = Grammar::compile(
            r"
            rule gap raw inline = [ ]+ | comment
            rule comment raw = `;` [^\r\n]*
            rule word = [a-z]+
        ",
        )
        .unwrap();
        let file = [("", "gap#comment @comment")];
        assert_eq!(
            Selectors::highlights(&grammar, &file).err().unwrap().kind,
            SelectorErrorKind::NoMatch("gap#comment".into())
        );
        let grammar = grammar.with_trivia_policy(TriviaPolicy::Rule("gap"));
        let roles = Selectors::highlights(&grammar, &file).unwrap();
        let tree = grammar.parser().parse("word", "word ; π", 0).unwrap();
        let comment = tree.root().leaves().last().unwrap().element();
        assert_eq!(comment.alternative_name, None);
        assert_eq!(roles.get(comment), Some("comment"));
    }

    #[test]
    fn explicit_labels_win_and_complex_trivia_needs_a_label() {
        let grammar = Grammar::compile(
            r"
            rule trivia raw = comment | [!] #comment | [ ]+ | block #doc | (line)+
            rule comment raw = [?]
            rule block raw = [%]
            rule line raw = [;]
            rule word = [a-z]+
        ",
        )
        .unwrap();
        let roles = Selectors::highlights(&grammar, &[("", "trivia#comment @comment")]).unwrap();
        assert_eq!(
            crate::highlight::render(&grammar, "word", "? ! word", &roles).unwrap(),
            "2..3 comment \"!\"\n"
        );
        for invalid in ["trivia#block", "trivia#line", "trivia#missing"] {
            let file = format!("{invalid} @comment");
            assert_eq!(
                Selectors::highlights(&grammar, &[("", &file)])
                    .err()
                    .unwrap()
                    .kind,
                SelectorErrorKind::NoMatch(invalid.into())
            );
        }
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

#[cfg(all(test, feature = "codegen"))]
#[test]
fn a_build_script_cannot_export_its_function_pointer() {
    let rules = Selectors::default().with_fallback(|_| Some("fallback"));
    assert_eq!(
        emit(&rules),
        Err(crate::codegen::GenerateError::SelectorFallback)
    );
}
