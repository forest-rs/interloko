//! Borrowed and owned parse trees, parse reports, metrics, and rule counts.
//!
//! This module owns [`RuleNode`], [`OwnedRuleNode`], their role/kind metadata
//! and preorder iterators, [`Parse`], [`ParseReport`], [`RecoveryReport`],
//! [`ParseMetrics`], and [`RuleCount`] reporting helpers.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::num::NonZeroU32;

use crate::error::ParseError;
use crate::{CompiledGrammar, GrammarAction, GrammarActionTerm, Span};

/// Structural role of a [`RuleNode`].
///
/// [`RuleNode::role`] returns this value so callers can distinguish named
/// grammar-rule nodes from anonymous syntax leaves without parsing
/// [`RuleNodeKind`] labels themselves. This is presentation and query metadata;
/// it does not affect matching.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add roles without
/// forcing a breaking change on downstream pattern matches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuleNodeRole {
    /// A node produced by a named grammar rule.
    NamedRule,
    /// A node produced by a literal token expression.
    Literal,
    /// A node produced by a character-class expression.
    CharacterClass,
    /// A node produced by an opaque `until(...)` expression.
    OpaqueRegion,
    /// Complete input of a lossless parse, including outer trivia.
    Region,
    /// Skipped source retained by a lossless parse.
    Trivia,
    /// A synthetic node inserted by recovery to cover source that
    /// the matcher could not parse. Only produced by recovering
    /// entry points such as [`interpret_region_recovering`](crate::interpret_region_recovering); never
    /// produced by ordinary parsing.
    RecoveryError,
}

/// Stable kind metadata for a [`RuleNode`].
///
/// The kind borrows names, literal tokens, and delimiter text from the grammar
/// rule that produced the node. [`RuleNode::text`] separately borrows the
/// matched bytes from the parsed source.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add node kinds
/// without forcing a breaking change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuleNodeKind<'g> {
    /// A node produced by a named grammar rule.
    Rule {
        /// Matched grammar rule name.
        name: &'g str,
        /// One-based layer that declared the matched action, if any.
        /// Use the node's `action` method to borrow the descriptor.
        action_layer: Option<NonZeroU32>,
    },
    /// A named leaf produced by a `token` rule.
    Token {
        /// Matched rule name.
        name: &'g str,
        /// Layer that declared the winning action, if present.
        action_layer: Option<NonZeroU32>,
    },
    /// A node produced by a literal expression.
    Literal {
        /// Literal token from the grammar.
        value: &'g str,
    },
    /// A node produced by a character-class expression.
    CharacterClass {
        /// Character-class expression from the grammar.
        value: &'g str,
    },
    /// A node produced by an opaque `until(...)` expression.
    OpaqueRegion {
        /// Delimiter that ended the opaque region.
        delimiter: &'g str,
    },
    /// A lossless region wrapping the requested rule and its outer trivia.
    Region,
    /// One skipped match. The node's `alternative_name` holds the grammar
    /// label, or `whitespace` or `comment` for default trivia.
    Trivia {
        /// The grammar's trivia rule, or `None` for the default policy.
        rule: Option<&'g str>,
    },
    /// Synthetic node inserted by recovering parse paths to cover a
    /// source region the matcher could not parse. The node's
    /// [`RuleNode::span`] and [`RuleNode::text`] describe the
    /// skipped region. Only produced by recovering entry points
    /// such as [`interpret_region_recovering`](crate::interpret_region_recovering).
    RecoveryError,
}

impl<'g> RuleNodeKind<'g> {
    /// Returns the structural role for this node kind.
    #[must_use]
    pub const fn role(self) -> RuleNodeRole {
        match self {
            Self::Rule { .. } | Self::Token { .. } => RuleNodeRole::NamedRule,
            Self::Literal { .. } => RuleNodeRole::Literal,
            Self::CharacterClass { .. } => RuleNodeRole::CharacterClass,
            Self::OpaqueRegion { .. } => RuleNodeRole::OpaqueRegion,
            Self::Region => RuleNodeRole::Region,
            Self::Trivia { .. } => RuleNodeRole::Trivia,
            Self::RecoveryError => RuleNodeRole::RecoveryError,
        }
    }

    /// Returns the named grammar rule, if this is a named-rule node.
    #[must_use]
    pub const fn name(self) -> Option<&'g str> {
        match self {
            Self::Rule { name, .. } | Self::Token { name, .. } => Some(name),
            _ => None,
        }
    }

    /// Returns the literal grammar token, if this is a literal node.
    #[must_use]
    pub const fn literal(self) -> Option<&'g str> {
        match self {
            Self::Literal { value } => Some(value),
            _ => None,
        }
    }

    /// Returns the character-class expression, if this is a character-class node.
    #[must_use]
    pub const fn character_class(self) -> Option<&'g str> {
        match self {
            Self::CharacterClass { value } => Some(value),
            _ => None,
        }
    }

    /// Returns the opaque delimiter, if this is an opaque-region node.
    #[must_use]
    pub const fn opaque_delimiter(self) -> Option<&'g str> {
        match self {
            Self::OpaqueRegion { delimiter } => Some(delimiter),
            _ => None,
        }
    }

    /// Returns the stable display label used in diagnostics and reports.
    #[must_use]
    pub fn label(self) -> RuleNodeKindLabel<'g> {
        RuleNodeKindLabel(self)
    }
}

/// Display wrapper returned by [`RuleNodeKind::label`].
pub struct RuleNodeKindLabel<'g>(RuleNodeKind<'g>);

impl fmt::Display for RuleNodeKindLabel<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            RuleNodeKind::Rule { name, .. } | RuleNodeKind::Token { name, .. } => {
                formatter.write_str(name)
            }
            RuleNodeKind::Literal { value } => write!(formatter, "literal:{value}"),
            RuleNodeKind::CharacterClass { value } => write!(formatter, "class:{value}"),
            RuleNodeKind::OpaqueRegion { delimiter } => write!(formatter, "until:{delimiter}"),
            RuleNodeKind::Region => formatter.write_str("region"),
            RuleNodeKind::Trivia { .. } => formatter.write_str("trivia"),
            RuleNodeKind::RecoveryError => formatter.write_str("recovery-error"),
        }
    }
}

impl RuleNodeRole {
    /// Returns the stable role token used in dumps and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NamedRule => "named-rule",
            Self::Literal => "literal",
            Self::CharacterClass => "character-class",
            Self::OpaqueRegion => "opaque-region",
            Self::Region => "region",
            Self::Trivia { .. } => "trivia",
            Self::RecoveryError => "recovery-error",
        }
    }
}

impl fmt::Display for RuleNodeRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Parse tree node produced by interpreted matching.
///
/// [`interpret_region`](crate::interpret_region) returns a [`Parse`] whose [`Parse::root`] is a
/// `RuleNode`. Use [`RuleNode::action`] to retrieve the [`GrammarAction`]
/// for the matched branch.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add per-node
/// metadata without forcing a breaking change.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RuleNode<'g, 's> {
    /// Grammar node kind.
    pub kind: RuleNodeKind<'g>,
    /// Matched source span.
    pub span: Span,
    /// Matched source text borrowed from the parsed region.
    pub text: &'s str,
    /// Child rule/literal/class nodes produced while matching this rule.
    pub children: Vec<RuleNode<'g, 's>>,
    /// Optional binding name attached by a parent `name:expr` wrapper.
    ///
    /// When a [`RuleExpression::Named`](crate::RuleExpression::Named) participates in the match, the
    /// matcher tags each child this expression produced with the binding
    /// `name`. Actions can resolve such children by name via
    /// [`RuleNode::find_by_binding`].
    pub binding_name: Option<&'g str>,
    /// Explicit label of the successful branch on this rule node.
    pub alternative_name: Option<&'g str>,
}

impl<'g, 's> RuleNode<'g, 's> {
    /// Returns the structural role of this parse-tree node.
    #[must_use]
    pub fn role(&self) -> RuleNodeRole {
        self.kind.role()
    }

    /// Returns the grammar rule name when this is a named-rule node.
    #[must_use]
    pub fn name(&self) -> Option<&'g str> {
        self.kind.name()
    }

    /// Borrows the action declared by the branch that actually matched.
    ///
    /// Pass the compiled grammar used for this parse. This follows the
    /// winning declaration through edits, local references and `super`,
    /// including unlabeled alternatives. No action is executed.
    #[must_use]
    pub fn action<'a>(&self, grammar: &'a CompiledGrammar<'g>) -> Option<&'a GrammarAction<'g>> {
        let (RuleNodeKind::Rule { name, action_layer }
        | RuleNodeKind::Token { name, action_layer }) = self.kind
        else {
            return None;
        };
        grammar.action_at(action_layer?, name)
    }

    /// Iterates over the direct children selected by a named action argument.
    ///
    /// A bare capture selects the first match. A starred capture selects
    /// every match in source order. Both prefer a binding declared in the
    /// rule over a rule name. An absent optional match gives an empty
    /// iterator. Missing arguments and non-capture values return `None`.
    pub fn captures<'a>(
        &'a self,
        action: &GrammarAction<'a>,
        argument: &str,
    ) -> Option<impl Iterator<Item = &'a Self> + 'a> {
        let (selector, limit) = Selector::from_term(action.argument(argument)?)?;
        Some(
            self.children
                .iter()
                .filter(move |child| selector.matches(child.name(), child.binding_name))
                .take(limit),
        )
    }

    /// Returns true when this node is a named grammar rule with `rule_name`.
    #[must_use]
    pub fn is_rule(&self, rule_name: &str) -> bool {
        self.name() == Some(rule_name)
    }

    /// Returns true when this node came from a named grammar rule.
    #[must_use]
    pub fn is_named(&self) -> bool {
        self.role() == RuleNodeRole::NamedRule
    }

    /// Returns true for nodes other than named grammar rules, including
    /// trivia and region wrappers.
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        !self.is_named()
    }

    /// Returns the literal token text for literal nodes.
    #[must_use]
    pub fn literal(&self) -> Option<&str> {
        self.kind.literal()
    }

    /// Returns the character-class expression for character-class nodes.
    #[must_use]
    pub fn character_class(&self) -> Option<&str> {
        self.kind.character_class()
    }

    /// Returns the delimiter for opaque-region nodes.
    #[must_use]
    pub fn opaque_delimiter(&self) -> Option<&str> {
        self.kind.opaque_delimiter()
    }

    /// Resolves a file-relative span within this node's original text.
    /// Returns `None` outside the node or at invalid UTF-8 boundaries.
    #[must_use]
    pub fn text_at(&self, span: Span) -> Option<&'s str> {
        self.text
            .get(span.start.checked_sub(self.span.start)?..span.end.checked_sub(self.span.start)?)
    }

    /// Iterates over terminal nodes in source order. For lossless trees,
    /// concatenating their text reconstructs the entire region.
    pub fn leaves(&self) -> impl Iterator<Item = &Self> {
        self.walk().filter(|node| node.children.is_empty())
    }

    /// Returns a preorder iterator over this node and all descendants.
    #[must_use]
    pub fn walk(&self) -> RuleNodeWalk<'_, 'g, 's> {
        RuleNodeWalk { stack: vec![self] }
    }

    /// Returns the first named grammar-rule node with `rule_name`.
    #[must_use]
    pub fn find_rule(&self, rule_name: &str) -> Option<&RuleNode<'g, 's>> {
        self.walk().find(|node| node.is_rule(rule_name))
    }

    /// Returns all named grammar-rule nodes with `rule_name`.
    #[must_use]
    pub fn find_rules(&self, rule_name: &str) -> Vec<&RuleNode<'g, 's>> {
        self.walk().filter(|node| node.is_rule(rule_name)).collect()
    }

    /// Returns all nodes with the requested structural role.
    #[must_use]
    pub fn find_by_role(&self, role: RuleNodeRole) -> Vec<&RuleNode<'g, 's>> {
        self.walk().filter(|node| node.role() == role).collect()
    }

    /// Returns the first direct child whose binding name matches.
    ///
    /// Bindings are attached by a parent `name:expr` wrapper; see
    /// [`RuleExpression::Named`](crate::RuleExpression::Named). This helper searches only the direct
    /// children of this node — the typical case where an action wants
    /// the child a binding refers to.
    #[must_use]
    pub fn find_by_binding(&self, name: &str) -> Option<&RuleNode<'g, 's>> {
        self.children
            .iter()
            .find(|child| child.binding_name == Some(name))
    }

    /// Returns the smallest node that fully contains `span`.
    ///
    /// This is useful when a caller has a source byte range and wants the most
    /// specific parse-tree node that explains it.
    #[must_use]
    pub fn smallest_covering_span(&self, span: Span) -> Option<&RuleNode<'g, 's>> {
        if !self.span.contains_span(span) {
            return None;
        }
        self.children
            .iter()
            .filter_map(|child| child.smallest_covering_span(span))
            .min_by_key(|node| node.span.end.saturating_sub(node.span.start))
            .or(Some(self))
    }

    /// Returns every node in this subtree whose span is fully contained in
    /// `span`, in preorder, including this node when it qualifies.
    ///
    /// Useful when a caller has an edit region or selection range and wants
    /// every parse-tree node that is contained in it.
    #[must_use]
    pub fn descendants_in_span(&self, span: Span) -> Vec<&RuleNode<'g, 's>> {
        self.walk()
            .filter(|node| span.contains_span(node.span))
            .collect()
    }

    /// Returns the path of nodes covering `offset`, root first.
    ///
    /// The returned vector starts at this node and walks down through the
    /// children that contain `offset`, ending at the smallest covering node.
    /// Returns an empty vector when this node does not contain `offset`.
    #[must_use]
    pub fn path_to_offset(&self, offset: usize) -> Vec<&RuleNode<'g, 's>> {
        let mut path = Vec::new();
        if !self.span.contains_offset(offset) {
            return path;
        }
        let mut current = self;
        path.push(current);
        loop {
            let next = current
                .children
                .iter()
                .find(|child| child.span.contains_offset(offset));
            match next {
                Some(child) => {
                    path.push(child);
                    current = child;
                }
                None => return path,
            }
        }
    }
}

impl RuleNode<'_, '_> {
    /// Returns the deepest *named-rule* node whose span contains `offset`.
    ///
    /// Filters out literal, character-class, and opaque-region nodes
    /// so the result is the most specific named grammar rule active
    /// at the offset — useful for editor consumers that want to ask
    /// "what rule is the cursor in?" without seeing punctuation
    /// tokens.
    ///
    /// In a successful root parse this practically always returns
    /// some named rule: when the offset falls on punctuation or
    /// trivia, the walk falls back to the enclosing rule whose span
    /// covers that text. `None` is reserved for the case where
    /// `offset` lies entirely outside this subtree's span.
    #[must_use]
    pub fn rule_at_offset(&self, offset: usize) -> Option<&RuleNode<'_, '_>> {
        self.path_to_offset(offset)
            .into_iter()
            .rev()
            .find(|node| node.is_named())
    }
}

/// Owned, lifetime-free parse tree that mirrors [`RuleNode`].
///
/// The borrowed [`RuleNode`] is convenient inside the parser but it
/// borrows from both the grammar source and the parsed text, so it
/// can't be carried across those lifetimes. [`OwnedRuleNode`] is the
/// long-lived form for downstream consumers (compiler frontend,
/// editors, doc generators): produced once via
/// [`RuleNode::to_owned_tree`] and queried freely thereafter.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add
/// per-node metadata without breaking downstream pattern matches.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct OwnedRuleNode {
    /// Grammar node kind, with owned strings.
    pub kind: OwnedRuleNodeKind,
    /// Matched source span.
    pub span: Span,
    /// Matched source text (owned).
    pub text: String,
    /// Child rule/literal/class nodes produced while matching this rule.
    pub children: Vec<OwnedRuleNode>,
    /// Optional binding name attached by a parent `name:expr` wrapper.
    pub binding_name: Option<String>,
    /// Owned label of the successful branch on this rule node.
    pub alternative_name: Option<String>,
}

/// Owned analogue of [`RuleNodeKind`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OwnedRuleNodeKind {
    /// A node produced by a named grammar rule.
    Rule {
        /// Matched grammar rule name.
        name: String,
        /// One-based layer that declared the matched action, if any.
        /// Use the node's `action` method to borrow the descriptor.
        action_layer: Option<NonZeroU32>,
    },
    /// A named leaf produced by a `token` rule.
    Token {
        /// Matched rule name.
        name: String,
        /// Layer that declared the winning action, if present.
        action_layer: Option<NonZeroU32>,
    },
    /// A node produced by a literal expression.
    Literal {
        /// Literal token from the grammar.
        value: String,
    },
    /// A node produced by a character-class expression.
    CharacterClass {
        /// Character-class expression from the grammar.
        value: String,
    },
    /// A node produced by an opaque `until(...)` expression.
    OpaqueRegion {
        /// Delimiter that ended the opaque region.
        delimiter: String,
    },
    /// A lossless region wrapping the requested rule and its outer trivia.
    Region,
    /// One skipped match. The node's `alternative_name` holds the grammar
    /// label, or `whitespace` or `comment` for default trivia.
    Trivia {
        /// The grammar's trivia rule, or `None` for the default policy.
        rule: Option<String>,
    },
    /// Synthetic node inserted by recovering parse paths to cover a
    /// region the matcher could not parse. See [`RuleNodeKind::RecoveryError`].
    RecoveryError,
}

impl OwnedRuleNodeKind {
    /// Returns the structural role for this node kind.
    #[must_use]
    pub const fn role(&self) -> RuleNodeRole {
        match self {
            Self::Rule { .. } | Self::Token { .. } => RuleNodeRole::NamedRule,
            Self::Literal { .. } => RuleNodeRole::Literal,
            Self::CharacterClass { .. } => RuleNodeRole::CharacterClass,
            Self::OpaqueRegion { .. } => RuleNodeRole::OpaqueRegion,
            Self::Region => RuleNodeRole::Region,
            Self::Trivia { .. } => RuleNodeRole::Trivia,
            Self::RecoveryError => RuleNodeRole::RecoveryError,
        }
    }

    /// Returns the grammar rule name when this is a named-rule kind.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Rule { name, .. } | Self::Token { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }
}

impl OwnedRuleNode {
    /// Builds an owned copy of `node`, cloning all borrowed strings.
    #[must_use]
    pub fn from_rule_node(node: &RuleNode<'_, '_>) -> Self {
        Self {
            kind: match node.kind {
                RuleNodeKind::Rule { name, action_layer } => OwnedRuleNodeKind::Rule {
                    action_layer,
                    name: name.to_string(),
                },
                RuleNodeKind::Token { name, action_layer } => OwnedRuleNodeKind::Token {
                    action_layer,
                    name: name.to_string(),
                },
                RuleNodeKind::Literal { value } => OwnedRuleNodeKind::Literal {
                    value: value.to_string(),
                },
                RuleNodeKind::CharacterClass { value } => OwnedRuleNodeKind::CharacterClass {
                    value: value.to_string(),
                },
                RuleNodeKind::OpaqueRegion { delimiter } => OwnedRuleNodeKind::OpaqueRegion {
                    delimiter: delimiter.to_string(),
                },
                RuleNodeKind::Region => OwnedRuleNodeKind::Region,
                RuleNodeKind::Trivia { rule } => OwnedRuleNodeKind::Trivia {
                    rule: rule.map(ToString::to_string),
                },
                RuleNodeKind::RecoveryError => OwnedRuleNodeKind::RecoveryError,
            },
            span: node.span,
            text: node.text.to_string(),
            children: node.children.iter().map(Self::from_rule_node).collect(),
            binding_name: node.binding_name.map(ToString::to_string),
            alternative_name: node.alternative_name.map(ToString::to_string),
        }
    }

    /// Returns the structural role of this parse-tree node.
    #[must_use]
    pub fn role(&self) -> RuleNodeRole {
        self.kind.role()
    }

    /// Returns the grammar rule name when this is a named-rule node.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.kind.name()
    }

    /// Looks up the matched action as [`RuleNode::action`] does.
    /// Supply the same grammar stack that produced this tree.
    #[must_use]
    pub fn action<'a, 'g>(
        &self,
        grammar: &'a CompiledGrammar<'g>,
    ) -> Option<&'a GrammarAction<'g>> {
        let (OwnedRuleNodeKind::Rule { name, action_layer }
        | OwnedRuleNodeKind::Token { name, action_layer }) = &self.kind
        else {
            return None;
        };
        grammar.action_at((*action_layer)?, name)
    }

    /// Selects direct children for a named argument as [`RuleNode::captures`] does.
    pub fn captures<'a>(
        &'a self,
        action: &GrammarAction<'a>,
        argument: &str,
    ) -> Option<impl Iterator<Item = &'a Self> + 'a> {
        let (selector, limit) = Selector::from_term(action.argument(argument)?)?;
        Some(
            self.children
                .iter()
                .filter(move |child| selector.matches(child.name(), child.binding_name.as_deref()))
                .take(limit),
        )
    }

    /// Returns true when this node is a named grammar rule with `rule_name`.
    #[must_use]
    pub fn is_rule(&self, rule_name: &str) -> bool {
        self.name() == Some(rule_name)
    }

    /// Returns true when this node came from a named grammar rule.
    #[must_use]
    pub fn is_named(&self) -> bool {
        self.role() == RuleNodeRole::NamedRule
    }

    /// Resolves a file-relative span within this node's original text.
    /// Returns `None` outside the node or at invalid UTF-8 boundaries.
    #[must_use]
    pub fn text_at(&self, span: Span) -> Option<&str> {
        self.text
            .get(span.start.checked_sub(self.span.start)?..span.end.checked_sub(self.span.start)?)
    }

    /// Iterates over terminal nodes in source order. For lossless trees,
    /// concatenating their text reconstructs the entire region.
    pub fn leaves(&self) -> impl Iterator<Item = &Self> {
        self.walk().filter(|node| node.children.is_empty())
    }

    /// Returns a preorder iterator over this node and all descendants.
    pub fn walk(&self) -> OwnedRuleNodeWalk<'_> {
        OwnedRuleNodeWalk { stack: vec![self] }
    }

    /// Returns the smallest node that fully contains `span`.
    #[must_use]
    pub fn smallest_covering_span(&self, span: Span) -> Option<&OwnedRuleNode> {
        if !self.span.contains_span(span) {
            return None;
        }
        self.children
            .iter()
            .filter_map(|child| child.smallest_covering_span(span))
            .min_by_key(|node| node.span.end.saturating_sub(node.span.start))
            .or(Some(self))
    }

    /// Returns every node in this subtree whose span is fully contained
    /// in `span`, in preorder.
    #[must_use]
    pub fn descendants_in_span(&self, span: Span) -> Vec<&OwnedRuleNode> {
        self.walk()
            .filter(|node| span.contains_span(node.span))
            .collect()
    }

    /// Returns the path of nodes covering `offset`, root first.
    #[must_use]
    pub fn path_to_offset(&self, offset: usize) -> Vec<&OwnedRuleNode> {
        let mut path = Vec::new();
        if !self.span.contains_offset(offset) {
            return path;
        }
        let mut current = self;
        path.push(current);
        loop {
            let next = current
                .children
                .iter()
                .find(|child| child.span.contains_offset(offset));
            match next {
                Some(child) => {
                    path.push(child);
                    current = child;
                }
                None => return path,
            }
        }
    }

    /// Returns the deepest *named-rule* node whose span contains `offset`.
    ///
    /// Filters out literal, character-class, and opaque-region nodes
    /// so the result is the most specific named grammar rule active
    /// at the offset — useful for editor consumers that want to ask
    /// "what rule is the cursor in?" without seeing punctuation
    /// tokens.
    ///
    /// In a successful root parse this practically always returns
    /// some named rule: when the offset falls on punctuation or
    /// trivia, the walk falls back to the enclosing rule whose span
    /// covers that text. `None` is reserved for the case where
    /// `offset` lies entirely outside this subtree's span.
    #[must_use]
    pub fn rule_at_offset(&self, offset: usize) -> Option<&OwnedRuleNode> {
        self.path_to_offset(offset)
            .into_iter()
            .rev()
            .find(|node| node.is_named())
    }
}

impl RuleNode<'_, '_> {
    /// Builds an owned, lifetime-free copy of this parse tree.
    #[must_use]
    pub fn to_owned_tree(&self) -> OwnedRuleNode {
        OwnedRuleNode::from_rule_node(self)
    }
}

/// Preorder iterator returned by [`OwnedRuleNode::walk`].
pub struct OwnedRuleNodeWalk<'a> {
    stack: Vec<&'a OwnedRuleNode>,
}

impl<'a> Iterator for OwnedRuleNodeWalk<'a> {
    type Item = &'a OwnedRuleNode;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.stack.pop()?;
        self.stack.extend(node.children.iter().rev());
        Some(node)
    }
}

/// Preorder iterator returned by [`RuleNode::walk`].
///
/// The iterator yields the root node first, then each child subtree in source
/// order.
pub struct RuleNodeWalk<'a, 'g, 's> {
    stack: Vec<&'a RuleNode<'g, 's>>,
}

impl<'a, 'g, 's> Iterator for RuleNodeWalk<'a, 'g, 's> {
    type Item = &'a RuleNode<'g, 's>;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.stack.pop()?;
        self.stack.extend(node.children.iter().rev());
        Some(node)
    }
}

/// Interpreted parse result returned by [`interpret_region`](crate::interpret_region).
///
/// The root is the node for the requested root rule. If complete-region parsing
/// fails, callers receive [`ParseError`] instead.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Parse<'g, 's> {
    /// Requested rule for ordinary parsing, or the complete region
    /// for [`crate::interpret_region_lossless`].
    pub root: RuleNode<'g, 's>,
}

/// Partial parse report returned by [`inspect_region`](crate::inspect_region).
///
/// This is for inspection and tooling. It is not recovery and it does not make
/// an incomplete parse successful: [`ParseReport::error`] is populated whenever
/// complete-region parsing failed. When the root rule matched before trailing
/// input failed, [`ParseReport::root`] preserves that matched tree so callers
/// can still inspect it. [`crate::inspect_region_lossless`] also retains
/// unmatched bytes under a region wrapper on failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseReport<'g, 's> {
    /// Matched root node, if the root rule itself matched.
    pub root: Option<RuleNode<'g, 's>>,
    /// Complete-region parse failure, if parsing did not consume the region.
    pub error: Option<ParseError<'g>>,
    /// Parser work counters collected while producing this report.
    pub metrics: ParseMetrics,
}

impl<'g, 's> ParseReport<'g, 's> {
    /// Returns true when the report represents a complete successful parse.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        self.root.is_some() && self.error.is_none()
    }

    /// Diagnose explicit recovery alternatives in the winning parse.
    ///
    /// Pass the grammar used for inspection. A named fallback annotated
    /// `@recover=item` becomes one [`RuleNodeKind::RecoveryError`] leaf.
    /// Its text is diagnosed against the effective `item` rule, preserving
    /// source offsets. An outer fallback subsumes nested ones. A trailing
    /// region error is retained after these errors.
    ///
    /// Put fallbacks after valid choices in a separate editing layer.
    /// Ordinary matching treats annotations as inert. Use the strict grammar
    /// for validation. Metrics exclude the individual diagnostic queries.
    #[must_use]
    pub fn with_recovery(mut self, grammar: &CompiledGrammar<'g>) -> RecoveryReport<'g, 's> {
        let mut errors = Vec::new();
        if let Some(root) = &mut self.root {
            mark_recovery(grammar, root, &mut errors);
        }
        errors.extend(self.error);
        RecoveryReport {
            root: self.root,
            errors,
            metrics: self.metrics,
        }
    }

    /// Converts this report into the success/failure result shape used
    /// by [`interpret_region`](crate::interpret_region).
    pub fn into_result(self) -> Result<Parse<'g, 's>, ParseError<'g>> {
        match (self.root, self.error) {
            (Some(root), None) => Ok(Parse { root }),
            (_, Some(error)) => Err(error),
            (None, None) => Err(ParseError {
                span: Span::default(),
                expected: Vec::new(),
            }),
        }
    }
}

fn mark_recovery<'g>(
    grammar: &CompiledGrammar<'g>,
    node: &mut RuleNode<'g, '_>,
    errors: &mut Vec<ParseError<'g>>,
) {
    if let Some(target) = node
        .name()
        .and_then(|name| grammar.rule(name))
        .and_then(|rule| rule.annotation_value("recover"))
    {
        errors.push(crate::interpret_rule_error_compiled(
            grammar,
            target,
            node.text,
            0,
            node.span.start,
        ));
        node.kind = RuleNodeKind::RecoveryError;
        node.children = Vec::new();
        node.alternative_name = None;
        return;
    }
    for child in &mut node.children {
        mark_recovery(grammar, child, errors);
    }
}

/// Result of a recovering parse.
///
/// [`ParseReport::with_recovery`] converts grammar-selected fallback matches
/// to error leaves at arbitrary depth. The top-level repetition API below
/// instead searches for the next matching item.
///
/// Returned by [`interpret_region_recovering`](crate::interpret_region_recovering). The root node always
/// covers the requested region; unparsable spans are represented as
/// [`RuleNodeKind::RecoveryError`] children inline in the root's
/// `children`. The `errors` vector lists every parse failure the
/// recovery had to skip past, in source order — editor
/// consumers can use both: the tree drives navigation, the errors
/// drive diagnostics.
///
/// When the root rule is not a recoverable shape (not a top-level
/// `Rule(...)*` / `Rule(...)+` repetition) the matcher falls back to
/// [`inspect_region_compiled`](crate::inspect_region_compiled) and surfaces the result through this
/// shape; in that case [`Self::root`] may be `None`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryReport<'g, 's> {
    /// Recovered root node spanning the whole requested region, or
    /// `None` when the matcher could not begin the root rule at all
    /// (only possible on the non-repetition fallback path).
    pub root: Option<RuleNode<'g, 's>>,
    /// Parse failures the recovery skipped past, in source order.
    pub errors: Vec<ParseError<'g>>,
    /// Parser work counters collected while producing this report.
    pub metrics: ParseMetrics,
}

impl<'g, 's> RecoveryReport<'g, 's> {
    pub(crate) fn from_inspect(report: ParseReport<'g, 's>) -> Self {
        Self {
            root: report.root,
            errors: report.error.into_iter().collect(),
            metrics: report.metrics,
        }
    }
}

/// Parser work counters for one interpreted parse.
///
/// Region parsers defer expected fragments until the root fails. Work
/// counters include that diagnostic replay. `memo_entries` counts entries
/// retained by the final pass. Successful parses and trailing input errors
/// require only one pass.
///
/// Reports return this value so callers can inspect whether packrat
/// memoization is doing useful work without changing parse semantics.
/// The counters are per parse only; the kernel does not keep a
/// persistent cache across calls. Memo hits, misses, and entries cover
/// both named-rule dispatch and parametric-rule application.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParseMetrics {
    /// Number of concrete named-rule dispatches requested.
    pub rule_attempts: usize,
    /// Number of dispatches or parametric applications satisfied from
    /// the per-parse memo table.
    pub memo_hits: usize,
    /// Number of dispatches or parametric applications that missed the
    /// memo table and evaluated the rule body.
    pub memo_misses: usize,
    /// Number of entries stored in all memo tables at the end of the parse.
    pub memo_entries: usize,
    /// Number of memo entries compared while resolving lookups.
    ///
    /// The memo tables are indexed by input position, so a lookup only
    /// compares entries recorded at that position. This counter therefore
    /// stays proportional to `memo_hits + memo_misses` (bounded by the
    /// number of distinct rules tried at one position) rather than growing
    /// with the size of the input.
    pub memo_probes: usize,
    /// Number of match nodes recorded while parsing, including nodes
    /// from alternatives that were later abandoned.
    ///
    /// Memo hits share the node recorded by the original match instead
    /// of copying its subtree, so this counter measures matching work
    /// and memory, not the size of the returned tree.
    pub nodes_recorded: usize,
}

/// Counts parse tree nodes per rule name.
///
/// Pass a [`RuleNode`], usually [`Parse::root`], to summarize which grammar
/// nodes contributed to a parse. This includes anonymous literal, character
/// class, and opaque-region nodes. Use [`named_rule_counts`] when the caller
/// wants counts for grammar rules only.
#[must_use]
pub fn rule_counts<'g>(root: &RuleNode<'g, '_>) -> Vec<RuleCount<'g>> {
    let mut counts = Vec::<RuleCount>::new();
    count_rule(root, &mut counts, true);
    counts
}

/// Counts named grammar-rule nodes per rule name.
///
/// Pass a [`RuleNode`], usually [`Parse::root`], to summarize which named
/// grammar rules contributed to a parse. Literal and character-class nodes
/// are excluded from the counts.
#[must_use]
pub fn named_rule_counts<'g>(root: &RuleNode<'g, '_>) -> Vec<RuleCount<'g>> {
    let mut counts = Vec::<RuleCount>::new();
    count_rule(root, &mut counts, false);
    counts
}

/// Count for one parse-tree rule name returned by [`rule_counts`].
///
/// This is a reporting/provenance record, not parser input. It lets callers
/// show which rules were exercised without walking the parse tree themselves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuleCount<'g> {
    /// Stable parse-tree node kind.
    pub node_kind: RuleNodeKind<'g>,
    /// Number of parse tree nodes for this rule.
    pub node_count: usize,
}

impl<'g> RuleCount<'g> {
    /// Returns the node label used when displaying this count.
    #[must_use]
    pub fn label(&self) -> RuleNodeKindLabel<'g> {
        self.node_kind.label()
    }

    /// Returns the named grammar rule, if this count is for a named-rule node.
    #[must_use]
    pub const fn rule_name(&self) -> Option<&'g str> {
        self.node_kind.name()
    }
}

fn count_rule<'g>(
    node: &RuleNode<'g, '_>,
    counts: &mut Vec<RuleCount<'g>>,
    include_anonymous: bool,
) {
    if include_anonymous || node.is_named() {
        if let Some(count) = counts.iter_mut().find(|count| count.node_kind == node.kind) {
            count.node_count = count.node_count.saturating_add(1);
        } else {
            counts.push(RuleCount {
                node_kind: node.kind,
                node_count: 1,
            });
        }
    }
    for child in &node.children {
        count_rule(child, counts, include_anonymous);
    }
}

pub(crate) enum Selector<'g> {
    Rule(&'g str),
    Binding(&'g str),
}

impl<'g> Selector<'g> {
    pub(crate) fn from_term(term: &GrammarActionTerm<'g>) -> Option<(Self, usize)> {
        use GrammarActionTerm as Term;
        match term {
            Term::Capture { rule } => Some((Self::Rule(rule), 1)),
            Term::CaptureAll { rule } => Some((Self::Rule(rule), usize::MAX)),
            Term::CaptureByName { name } => Some((Self::Binding(name), 1)),
            Term::CaptureAllByName { name } => Some((Self::Binding(name), usize::MAX)),
            _ => None,
        }
    }

    pub(crate) fn matches(&self, rule: Option<&str>, binding: Option<&str>) -> bool {
        match self {
            Self::Rule(name) => rule == Some(name),
            Self::Binding(name) => binding == Some(name),
        }
    }
}
