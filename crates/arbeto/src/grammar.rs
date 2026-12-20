//! Authored grammar rules, annotations, compiled lookup tables, and inheritance.
//!
//! This module owns [`TRIVIA_RULE_NAME`], [`TriviaMode`], [`TriviaPolicy`],
//! [`RuleDefinitionKind`], [`RuleAnnotation`], [`SourceAuthoredRule`],
//! [`EffectiveRuleResolution`], [`OverriddenRule`], [`EffectiveRule`],
//! [`CompiledGrammar`], and the internal [`RuleLookup`] adapter used by the
//! matcher to resolve rules across single-slice and inherited grammars.

mod analysis;
mod composition;
mod consumption;
mod first;
pub(crate) use first::First;

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
pub use analysis::{GrammarAnalysis, RuleCall};
use composition::Edit;
pub(crate) use composition::Origin;
pub use composition::{AlternativeChange, AlternativeChangeKind, AlternativeExplanation};
pub use consumption::{Consumption, Repetition};
use core::fmt;
use core::num::NonZeroU32;

use crate::Span;
use crate::error::{GrammarInheritanceError, GrammarSourceDiagnostic, GrammarSourceDiagnosticCode};
use crate::expr::{GrammarAction, RuleExpression};
use crate::source::{GrammarSourceHeader, ParsedGrammarSource};

/// Conventional rule name used for grammar-authored trivia skipping.
///
/// When a grammar defines a rule named `trivia` (for example
/// `rule trivia raw = [\s] | hash-comment`), [`CompiledGrammar::compile`] and
/// the slice-taking matching entry points automatically select
/// [`TriviaPolicy::Rule("trivia")`](TriviaPolicy::Rule) unless the caller
/// overrides the policy explicitly via [`CompiledGrammar::with_trivia_policy`].
pub const TRIVIA_RULE_NAME: &str = "trivia";

/// How a successful rule contributes to the syntax tree.
///
/// Independent of trivia skipping and the language recognized. A requested
/// root stays addressable. Labels, actions and recovery annotations retain
/// their enclosing rule even when it could otherwise be elided.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuleShape {
    /// Keep the normal rule boundary. Plain parametric applications splice
    /// their children as before.
    #[default]
    Node,
    /// Splice the children into the caller in source order (`inline`).
    Inline,
    /// Elide a wrapper around one unbound child covering its span (`collapse`).
    Collapse,
    /// Emit a single named leaf containing the full matched text (`token`).
    /// The interior, including any internal trivia or bindings, is opaque.
    Token,
}

/// Whether a rule participates in grammar trivia skipping.
///
/// [`SourceAuthoredRule::trivia`] selects between skipping trivia according to
/// the grammar's [`TriviaPolicy`] ([`TriviaMode::Default`]) and treating
/// whitespace and comments as part of the matched source ([`TriviaMode::Raw`]).
/// Raw rules are useful for tokens with exact internal structure, such as
/// string literals or lexical trivia helper rules.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add modes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum TriviaMode {
    /// Trivia defined by the grammar's [`TriviaPolicy`] (by default,
    /// whitespace and `//` line comments) is skipped before every literal and
    /// at the rule boundary.
    #[default]
    Default,
    /// Trivia is not skipped at the rule boundary or before literals inside
    /// this rule's body. Rule references inside a raw rule are still evaluated
    /// according to the called rule's own trivia mode.
    Raw,
}

/// Grammar-wide policy for skipping trivia in non-`raw` rules.
///
/// Controls what [`interpret_region_compiled`](crate::interpret_region_compiled)
/// and its sibling entry points skip before non-`raw` rule boundaries, before
/// literals inside non-`raw` rules, and at the end of a non-`raw` root region.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add policies without
/// forcing a breaking change.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum TriviaPolicy<'g> {
    /// Default kernel trivia: whitespace and `//` line comments, including
    /// `///` documentation comments.
    #[default]
    Default,
    /// Skip trivia by repeatedly matching the named grammar rule until it
    /// fails or makes zero progress.
    ///
    /// While skipping trivia, recursive trivia skipping and farthest-error
    /// tracking are suspended. Lossless parsing retains a leaf for each
    /// skipped match. A nullable or cyclic trivia rule cannot
    /// loop infinitely because each step requires forward progress.
    Rule(&'g str),
    /// Disable automatic trivia skipping even for non-`raw` rules.
    None,
}

/// Inert metadata attached to a grammar rule.
///
/// Rule annotations are parsed from modifier tokens in grammar source, such as
/// `rule field @role=record-field = ...` or `rule item @recovery-sync = ...`.
/// The grammar kernel preserves them, but does not interpret their names or
/// values while matching. Callers can use annotations to carry editor,
/// formatter, recovery, documentation, or semantic-role hints alongside the
/// neutral grammar model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuleAnnotation<'g> {
    /// Annotation name without the leading `@`.
    pub name: &'g str,
    /// Optional annotation value after `=`.
    pub value: Option<&'g str>,
}

impl<'g> RuleAnnotation<'g> {
    /// Creates a rule annotation.
    #[must_use]
    pub const fn new(name: &'g str, value: Option<&'g str>) -> Self {
        Self { name, value }
    }

    /// Creates a flag-style annotation with no value.
    #[must_use]
    pub const fn flag(name: &'g str) -> Self {
        Self::new(name, None)
    }

    /// Returns the annotation name.
    #[must_use]
    pub const fn name(&self) -> &'g str {
        self.name
    }

    /// Returns the annotation value, if any.
    #[must_use]
    pub const fn value(&self) -> Option<&'g str> {
        self.value
    }
}

impl fmt::Display for RuleAnnotation<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.value {
            Some(value) => write!(formatter, "@{}={value}", self.name),
            None => write!(formatter, "@{}", self.name),
        }
    }
}

/// How a rule line was authored in grammar source.
///
/// Define rules with `=`, replace them with `:=`, or edit their ordered
/// alternatives with `+=` and `-=`.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add definition forms.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuleDefinitionKind {
    /// Ordinary rule definition (`rule name = body`).
    ///
    /// Introduces a new rule. Strict compilation rejects inherited names.
    #[default]
    Define,
    /// Explicit override of an ancestor rule (`rule name := body`).
    ///
    /// Replaces the ancestor rule of the same name and fails
    /// [`CompiledGrammar::validate_inheritance`] when no ancestor defines that
    /// rule.
    Override,
    /// Explicit extension of an ancestor rule (`rule name += body`).
    ///
    /// Prepends branches to the inherited ordered choice. Each branch
    /// retains the scope of its author. No implicit parent call is made.
    Extend,
    /// Remove inherited alternatives by label (`rule name -= first | second`).
    /// The authored expression contains plain names, represented as
    /// [`RuleExpression::Rule`] values. These are selectors, never calls.
    /// Without an inherited target, the effective choice is empty.
    Subtract,
}

impl RuleDefinitionKind {
    /// Returns the stable identifier used in dumps and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Define => "define",
            Self::Override => "override",
            Self::Extend => "extend",
            Self::Subtract => "subtract",
        }
    }
}

impl fmt::Display for RuleDefinitionKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How an effective rule in a [`CompiledGrammar`] was resolved.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add resolution
/// classifications without forcing a breaking change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EffectiveRuleResolution {
    /// Defined directly by this grammar without overriding an ancestor rule.
    Direct,
    /// Inherited unchanged from an ancestor grammar.
    Inherited,
    /// Defined directly by this grammar, replacing or extending an ancestor
    /// rule of the same name. Inspect [`SourceAuthoredRule::definition_kind`]
    /// to distinguish `=`, `:=`, `+=`, and `-=`.
    Override,
}

impl EffectiveRuleResolution {
    /// Returns the stable identifier used in dumps and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Inherited => "inherited",
            Self::Override => "override",
        }
    }
}

impl fmt::Display for EffectiveRuleResolution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Provenance of an ancestor rule overridden by a child grammar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverriddenRule<'a, 'g> {
    /// The ancestor's effective rule definition before the child overrode it.
    pub rule: &'a SourceAuthoredRule<'g>,
    /// Inheritance depth of the grammar that authored the overridden rule
    /// (`1` = immediate parent, `2` = grandparent, etc.).
    pub owner_depth: u32,
    /// Declared name of the grammar that authored the overridden rule, if named.
    pub owner_grammar: Option<&'g str>,
}

/// A slot in the base-first rule order of one compiled grammar stack.
///
/// An override keeps the same slot. A slot can be used with descendants
/// of its introducing layer, but has no meaning across unrelated stacks
/// or after popping and replacing that layer. Reacquire it by name there.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RuleId(usize);

/// An authored declaration in one compiled grammar stack.
///
/// Unlike a [`RuleId`], this identifies a particular definition, override
/// or edit. IDs of earlier declarations survive pushing more layers.
/// Use [`CompiledGrammar::declaration`] with the same stack. IDs are
/// positional and can be reused after popping a layer.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DeclarationId(usize);

/// Read-only descriptor for one effective rule in a [`CompiledGrammar`].
///
/// Combines the resolved [`SourceAuthoredRule`] with its inheritance
/// provenance: whether the rule was introduced directly, inherited unchanged
/// from an ancestor, or overrides an ancestor's rule, together with the owning
/// grammar's depth and optional name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveRule<'a, 'g> {
    /// Logical slot shared by overrides of this rule.
    pub id: RuleId,
    /// Declaration that supplied or last edited the effective body.
    pub declaration_id: DeclarationId,
    /// Effective rule definition selected by this grammar.
    pub rule: &'a SourceAuthoredRule<'g>,
    /// How this rule was resolved relative to the parent chain.
    pub resolution: EffectiveRuleResolution,
    /// Inheritance depth at which `rule` was authored (`0` = this grammar,
    /// `1` = immediate parent, `2` = grandparent, etc.).
    pub owner_depth: u32,
    /// Declared name of the grammar that authored `rule`, if named.
    pub owner_grammar: Option<&'g str>,
    /// When [`Self::resolution`] is [`EffectiveRuleResolution::Override`],
    /// the ancestor rule that this direct rule overrides.
    pub overridden: Option<OverriddenRule<'a, 'g>>,
}

/// The original position of a top-level branch in a declaration.
///
/// Unlike a position in the effective choice, this stays fixed when a
/// descendant inserts or removes other branches. The same stack lifetime
/// applies as for [`DeclarationId`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AlternativeId {
    /// Definition, override or extension that contributed the branch.
    pub declaration: DeclarationId,
    /// Zero-based position in the author's [`RuleExpression::alternatives`].
    pub index: usize,
}

/// A labeled branch and its origin in an effective rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct NamedAlternative<'a, 'g> {
    /// Original branch, independent of its current matching order.
    pub id: AlternativeId,
    /// Label without the leading `#`.
    pub name: &'g str,
    /// Matched expression inside the label.
    pub expression: &'a RuleExpression<'g>,
    /// Grammar that contributed this branch, when named.
    pub owner_grammar: Option<&'g str>,
    /// Distance from the entry grammar to the contributing grammar.
    pub owner_depth: u32,
}

/// A rule parsed from grammar source.
///
/// [`parse_grammar_source`](crate::parse_grammar_source) returns a list of these. Pass that list to
/// [`interpret_region`](crate::interpret_region) or [`interpret_rule_error`](crate::interpret_rule_error) to match input. Callers may
/// adjust policy fields, such as [`SourceAuthoredRule::excluded_text`], before
/// interpreting.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add per-rule
/// policy fields (such as trivia mode) without forcing a breaking change.
/// Construct values via [`parse_grammar_source`](crate::parse_grammar_source) or
/// [`SourceAuthoredRule::new`] and tweak through provided builder methods.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct SourceAuthoredRule<'g> {
    /// Rule name.
    pub name: &'g str,
    /// Rule expression consumed by [`interpret_region`](crate::interpret_region).
    pub expression: RuleExpression<'g>,
    /// Optional deterministic action descriptor parsed from `=> ...`.
    ///
    /// This crate records the action so callers can interpret it later; the
    /// matcher does not execute it. After `+=` or `-=`, this field is `None`.
    /// Each branch keeps its own [`RuleExpression::Transform`].
    pub action: Option<GrammarAction<'g>>,
    /// Complete matched text values rejected after the expression matches.
    ///
    /// This is a neutral escape hatch for identifier-like rules that need a
    /// caller-owned reserved-word policy without baking any one language into
    /// the grammar kernel.
    pub excluded_text: Vec<&'g str>,
    /// Inert rule annotations parsed from `@name` or `@name=value`
    /// modifier tokens in the rule header.
    pub annotations: Vec<RuleAnnotation<'g>>,
    /// Source span in the grammar source.
    pub source_span: Span,
    /// Syntax contributed by this rule on a successful match.
    pub shape: RuleShape,
    /// Per-rule trivia policy. See [`TriviaMode`].
    pub trivia: TriviaMode,
    /// A `local` helper is bound in the grammar that wrote the call.
    /// Other references select the definition in the composed grammar.
    pub local: bool,
    /// Formal parameter names for a parametric rule definition.
    ///
    /// Surface syntax: `rule list-of<elem, sep> = ...`. Each parameter
    /// is a name that, when referenced as a [`RuleExpression::Rule`]
    /// inside the body, is substituted with the argument supplied by
    /// the invoking [`RuleExpression::Apply`]. Empty for non-parametric
    /// rules.
    pub params: Vec<&'g str>,
    /// Definition operator used when authoring this rule (`=`, `:=`, `+=`, or `-=`).
    pub definition_kind: RuleDefinitionKind,
}

impl<'g> SourceAuthoredRule<'g> {
    /// Constructs a plain rule definition from a name and expression.
    ///
    /// Useful for callers that already hold parsed [`RuleExpression`] values
    /// (such as compiler-projected grammars) and want to assemble a
    /// [`CompiledGrammar`] without re-serializing to `.arbeto` source.
    #[must_use]
    pub fn new(name: &'g str, expression: RuleExpression<'g>) -> Self {
        Self {
            name,
            expression,
            action: None,
            excluded_text: Vec::new(),
            annotations: Vec::new(),
            source_span: Span::default(),
            shape: RuleShape::Node,
            trivia: TriviaMode::Default,
            local: false,
            params: Vec::new(),
            definition_kind: RuleDefinitionKind::Define,
        }
    }

    // Preserve declaration metadata without cloning the original expression.
    // Actions stay on the branches contributed by their author.
    fn effective_choice(&self, branches: Vec<RuleExpression<'g>>) -> Self {
        Self {
            name: self.name,
            expression: RuleExpression::Choice(branches),
            action: None,
            excluded_text: self.excluded_text.clone(),
            annotations: self.annotations.clone(),
            source_span: self.source_span,
            shape: self.shape,
            trivia: self.trivia,
            local: self.local,
            params: self.params.clone(),
            definition_kind: self.definition_kind,
        }
    }

    /// Returns this rule with an explicit [`RuleDefinitionKind`].
    #[must_use]
    pub const fn with_definition_kind(mut self, kind: RuleDefinitionKind) -> Self {
        self.definition_kind = kind;
        self
    }

    /// Returns this rule with complete matched text exclusions attached.
    #[must_use]
    pub fn with_excluded_text(mut self, excluded_text: Vec<&'g str>) -> Self {
        self.excluded_text = excluded_text;
        self
    }

    /// Returns the first annotation with `name`.
    #[must_use]
    pub fn annotation(&self, name: &str) -> Option<&RuleAnnotation<'g>> {
        self.annotations
            .iter()
            .find(|annotation| annotation.name == name)
    }

    /// Returns the first value for annotation `name`.
    #[must_use]
    pub fn annotation_value(&self, name: &str) -> Option<&'g str> {
        self.annotation(name)
            .and_then(|annotation| annotation.value)
    }

    /// Returns every annotation with `name`, in source order.
    pub fn annotations_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a RuleAnnotation<'g>> + 'a {
        self.annotations
            .iter()
            .filter(move |annotation| annotation.name == name)
    }
}

/// A grammar with a precomputed name index for fast rule lookup.
///
/// [`CompiledGrammar::compile`] takes a list of rules (typically from
/// [`parse_grammar_source`](crate::parse_grammar_source)) and builds a sorted index alongside them. The
/// `*_compiled` matching entry points ([`interpret_region_compiled`](crate::interpret_region_compiled),
/// [`inspect_region_compiled`](crate::inspect_region_compiled), [`interpret_rule_error_compiled`](crate::interpret_rule_error_compiled)) use that
/// index for O(log n) name lookup. Each declaration gets a dense ID for
/// memoization. Plain choices and sequences like `term (op term)*` can
/// call rule slots directly. Inherited calls see the current implementation
/// of each slot.
///
/// Build once per grammar and reuse across many parses. Composition can
/// borrow parsed sources or take ownership of them. Each layer owns its
/// index and any choices it edits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompiledGrammar<'g> {
    // One-based from the base, so pushing another layer leaves existing
    // action references valid. The rule name identifies the declaration.
    layer: NonZeroU32,
    /// Each layer appends a disjoint range of declaration IDs. Overriding a
    /// slot changes its declaration ID while preserving its rule ID.
    first_id: usize,
    /// Declared dependency, independent of the previous composition state.
    header: GrammarSourceHeader<'g>,
    /// Authored rules, in source order. Only edits need a separate resolved body.
    direct: Declarations<'g>,
    /// Effective rules keep their position when a stronger layer replaces them.
    slots: Vec<RuleSlot<'g>>,
    /// Calls resolved to slots, indexed by declaration. Descendants can
    /// reuse the same links because overrides keep the original slot.
    linked: Vec<Option<LinkedBody>>,
    /// Name prefixes and slot indices, sorted by full name then slot index.
    sorted_indices: Vec<(u64, usize)>,
    /// One candidate per bucket. Collisions use the sorted name index.
    direct_index: Vec<usize>,
    /// Previous composition state. Each branch uses its authoring
    /// layer for `local` helpers and `super`. Ordinary calls dispatch
    /// through the entry grammar.
    parent: Option<Box<CompiledGrammar<'g>>>,
    edits: BTreeMap<&'g str, Edit<'g>>,
    /// Grammar-wide policy for skipping trivia in non-`raw` rules.
    trivia_policy: TriviaPolicy<'g>,
}

/// Common patterns made entirely of ordinary rule calls. Calls still
/// cross a rule boundary, so internal cuts cannot commit the outer choice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LinkedBody {
    Choice(Box<[RuleId]>),
    /// `head (op rhs)*` or `head (op rhs)?`. The grammar selects the
    /// right operand, which may recurse for right-associative operators.
    Infix {
        head: RuleId,
        op: RuleId,
        rhs: RuleId,
        repeat: bool,
    },
}

/// Index into the owning grammar's declarations. Inheriting a rule copies
/// this location, so all layers use the same expression and action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RuleSlot<'g> {
    name: &'g str,
    depth: u32,
    index: usize,
    // Computed on the effective choice once, including additions and removals.
    left_recursive: bool,
    first: First,
}

impl<'g> RuleSlot<'g> {
    fn standalone(
        index: usize,
        rule: &SourceAuthoredRule<'g>,
        edits: &mut BTreeMap<&'g str, Edit<'g>>,
    ) -> Self {
        if rule.definition_kind != RuleDefinitionKind::Subtract {
            return Self::new(index, rule);
        }
        // Keep selectors available through direct_rule, but never let the
        // matcher or a subsequent extension treat them as branches.
        let edit = edits.entry(rule.name).or_insert_with(|| Edit {
            effective: rule.effective_choice(Vec::new()),
            origins: Vec::new(),
            error: Some(GrammarSourceDiagnosticCode::UnknownSuperRule),
        });
        Self::new(index, &edit.effective)
    }

    fn new(index: usize, rule: &SourceAuthoredRule<'g>) -> Self {
        Self {
            name: rule.name,
            depth: 0,
            index,
            left_recursive: crate::matcher::has_direct_left_recursion(rule),
            first: First::ANY,
        }
    }
}

// Compare the first eight bytes inline. Only names sharing this prefix
// need a full string comparison during binary search.
fn name_prefix(name: &str) -> u64 {
    let bytes = name.as_bytes();
    let mut prefix = [0; 8];
    let len = bytes.len().min(8);
    prefix[..len].copy_from_slice(&bytes[..len]);
    u64::from_be_bytes(prefix)
}

fn bucket(name: &str, len: usize) -> usize {
    let hash = name.bytes().fold(0usize, |n, b| {
        n.wrapping_mul(31).wrapping_add(usize::from(b))
    });
    hash & (len - 1)
}

fn direct_index(slots: &[RuleSlot<'_>]) -> Vec<usize> {
    let size = (slots.len() * 2).next_power_of_two();
    let mut index = vec![usize::MAX; size];
    // Earlier declarations win for unchecked duplicates.
    for (i, slot) in slots.iter().enumerate().rev() {
        index[bucket(slot.name, size)] = i;
    }
    index
}

fn sorted_indices(slots: &[RuleSlot<'_>]) -> Vec<(u64, usize)> {
    let mut indices: Vec<_> = (0..slots.len())
        .map(|i| (name_prefix(slots[i].name), i))
        .collect();
    indices.sort_unstable_by_key(|&(_, i)| (slots[i].name, i));
    indices
}

// Keep CompiledGrammar covariant so a long-lived parent can contribute
// to a shorter-lived dialect. Cow's associated Owned type makes it invariant.
#[derive(Clone, Debug, Eq)]
enum Declarations<'g> {
    Borrowed(&'g [SourceAuthoredRule<'g>]),
    Owned(Vec<SourceAuthoredRule<'g>>),
}

impl<'g> core::ops::Deref for Declarations<'g> {
    type Target = [SourceAuthoredRule<'g>];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(rules) => rules,
            Self::Owned(rules) => rules,
        }
    }
}

impl PartialEq for Declarations<'_> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

fn layer_rules<'g>(source: Cow<'g, ParsedGrammarSource<'g>>) -> Declarations<'g> {
    match source {
        Cow::Borrowed(source) => Declarations::Borrowed(&source.rules),
        Cow::Owned(source) => Declarations::Owned(source.rules),
    }
}

fn default_trivia_policy_for_rules<'g>(rules: &[SourceAuthoredRule<'g>]) -> TriviaPolicy<'g> {
    if rules.iter().any(|rule| rule.name == TRIVIA_RULE_NAME) {
        TriviaPolicy::Rule(TRIVIA_RULE_NAME)
    } else {
        TriviaPolicy::Default
    }
}

impl<'g> CompiledGrammar<'g> {
    /// Builds a compiled grammar from a rule list.
    ///
    /// When `rules` includes a rule named [`TRIVIA_RULE_NAME`] (`"trivia"`),
    /// the compiled grammar automatically selects
    /// [`TriviaPolicy::Rule(TRIVIA_RULE_NAME)`](TriviaPolicy::Rule); otherwise
    /// it uses [`TriviaPolicy::Default`]. Call [`Self::with_trivia_policy`] to
    /// override that selection explicitly.
    #[must_use]
    pub fn compile(rules: Vec<SourceAuthoredRule<'g>>) -> Self {
        Self::compile_inner(GrammarSourceHeader::default(), Declarations::Owned(rules))
    }

    /// Builds a named compiled grammar from a rule list.
    ///
    /// Equivalent to [`Self::compile`] followed by [`Self::with_name`].
    #[must_use]
    pub fn compile_named(name: &'g str, rules: Vec<SourceAuthoredRule<'g>>) -> Self {
        Self::compile(rules).with_name(name)
    }

    fn compile_inner(header: GrammarSourceHeader<'g>, rules: Declarations<'g>) -> Self {
        let trivia_policy = default_trivia_policy_for_rules(&rules);
        let mut edits = BTreeMap::new();
        let slots: Vec<_> = rules
            .iter()
            .enumerate()
            .map(|(index, rule)| RuleSlot::standalone(index, rule, &mut edits))
            .collect();
        let mut grammar = Self {
            layer: NonZeroU32::MIN,
            first_id: 0,
            header,
            direct: rules,
            sorted_indices: sorted_indices(&slots),
            direct_index: direct_index(&slots),
            linked: Vec::new(),
            slots,
            parent: None,
            edits,
            trivia_policy,
        };
        grammar.link_rules();
        grammar
    }

    /// Builds a compiled grammar that inherits from `parent`.
    ///
    /// Child rules take precedence over parent rules with the same name
    /// (override). Effective rules are ordered base-first: parent rules keep
    /// their order (with overrides replacing them in-place), followed by newly
    /// introduced child rules in declaration order. Extensions (`+=`)
    /// prepend alternatives to the inherited choice in source order.
    ///
    /// Trivia policy inheritance: when `rules` directly declares a rule named
    /// [`TRIVIA_RULE_NAME`] (`"trivia"`), the compiled child selects
    /// [`TriviaPolicy::Rule(TRIVIA_RULE_NAME)`](TriviaPolicy::Rule); otherwise
    /// it inherits `parent`'s [`TriviaPolicy`]. Call
    /// [`Self::with_trivia_policy`] to override the policy explicitly.
    ///
    /// This entry point is infallible: it does not check whether the
    /// merged grammar is structurally valid (for example whether every
    /// [`RuleExpression::Apply`] supplies the right number of
    /// arguments or whether every `:=` / `+=` / `-=` rule targets an existing
    /// ancestor rule). Use [`try_compile_with_parent`], [`resolve_stack`],
    /// or [`validate`] when strict compile-time validation is required.
    ///
    /// [`try_compile_with_parent`]: CompiledGrammar::try_compile_with_parent
    /// [`resolve_stack`]: CompiledGrammar::resolve_stack
    /// [`validate`]: CompiledGrammar::validate
    #[must_use]
    pub fn compile_with_parent(
        rules: Vec<SourceAuthoredRule<'g>>,
        parent: &CompiledGrammar<'g>,
    ) -> Self {
        let mut grammar = parent.clone();
        grammar.push_rules(GrammarSourceHeader::default(), Declarations::Owned(rules));
        grammar
    }

    /// Builds a named compiled grammar that inherits from `parent`.
    ///
    /// Equivalent to [`Self::compile_with_parent`] followed by
    /// [`Self::with_name`].
    #[must_use]
    pub fn compile_named_with_parent(
        name: &'g str,
        rules: Vec<SourceAuthoredRule<'g>>,
        parent: &CompiledGrammar<'g>,
    ) -> Self {
        Self::compile_with_parent(rules, parent).with_name(name)
    }

    fn push_rules(&mut self, header: GrammarSourceHeader<'g>, rules: Declarations<'g>) {
        let parent = &*self;
        let layer = parent.layer.checked_add(1).expect("grammar layer overflow");
        let trivia_policy = if rules.iter().any(|rule| rule.name == TRIVIA_RULE_NAME) {
            TriviaPolicy::Rule(TRIVIA_RULE_NAME)
        } else {
            parent.trivia_policy
        };
        let mut slots = Vec::with_capacity(parent.slots.len() + rules.len());
        slots.extend(parent.slots.iter().map(|slot| RuleSlot {
            depth: slot.depth + 1,
            ..*slot
        }));
        let mut edits = BTreeMap::new();
        for (index, rule) in rules.iter().enumerate() {
            let Some(RuleId(position)) = parent.rule_id(rule.name) else {
                slots.push(RuleSlot::standalone(index, rule, &mut edits));
                continue;
            };
            // Keep the first declaration for unchecked duplicate names.
            if slots[position].depth == 0 {
                slots.push(RuleSlot::new(index, rule));
                continue;
            }
            let effective = if matches!(
                rule.definition_kind,
                RuleDefinitionKind::Extend | RuleDefinitionKind::Subtract
            ) {
                let inherited = parent.slots[position];
                &edits
                    .entry(rule.name)
                    .or_insert_with(|| parent.compose_choice(rule, inherited, layer))
                    .effective
            } else {
                rule
            };
            slots[position] = RuleSlot::new(index, effective);
        }
        let child = Self {
            layer,
            first_id: parent.first_id + parent.direct.len(),
            header,
            direct: rules,
            sorted_indices: sorted_indices(&slots),
            direct_index: direct_index(&slots),
            linked: Vec::new(),
            slots,
            parent: None,
            edits,
            trivia_policy,
        };
        let previous = core::mem::replace(self, child);
        self.parent = Some(Box::new(previous));
        self.link_rules();
    }

    fn link_rules(&mut self) {
        self.compute_first_sets();
        self.linked = self
            .direct
            .iter()
            .map(|rule| self.link_body(rule))
            .collect();
    }

    fn link_body(&self, rule: &SourceAuthoredRule<'g>) -> Option<LinkedBody> {
        use RuleExpression::*;
        // Preserve parameter substitution, edited branch origins, and raw
        // rules that call helpers with their own trivia policies.
        if !rule.params.is_empty()
            || self.edits.contains_key(rule.name)
            || rule.trivia == TriviaMode::Raw
        {
            return None;
        }
        let link = |item: &RuleExpression<'_>| {
            let Rule(name) = item else { return None };
            let index = self.rule_id(name)?;
            let (target, _) = self.resolve_slot(self.slots[index.0]);
            (!target.local).then_some(index)
        };
        match &rule.expression {
            Choice(items) => Some(LinkedBody::Choice(
                items.iter().map(link).collect::<Option<_>>()?,
            )),
            Sequence(items) => {
                let [head, rest] = items.as_slice() else {
                    return None;
                };
                let (tail, repeat) = match rest {
                    ZeroOrMore(inner) => (inner, true),
                    Optional(inner) => (inner, false),
                    _ => return None,
                };
                let Sequence(pair) = tail.as_ref() else {
                    return None;
                };
                let [op, rhs] = pair.as_slice() else {
                    return None;
                };
                Some(LinkedBody::Infix {
                    head: link(head)?,
                    op: link(op)?,
                    rhs: link(rhs)?,
                    repeat,
                })
            }
            _ => None,
        }
    }

    /// Strict variant of [`compile_with_parent`] that runs [`validate`] on the
    /// merged grammar and returns any diagnostics as `Err`.
    ///
    /// Validates rule references, cross-grammar parametric arity
    /// ([`validate_parametric_arity`]) and explicit `:=` / `+=` / `-=` override/edit
    /// targets ([`validate_inheritance`]).
    ///
    /// [`compile_with_parent`]: CompiledGrammar::compile_with_parent
    /// [`validate`]: CompiledGrammar::validate
    /// [`validate_parametric_arity`]: CompiledGrammar::validate_parametric_arity
    /// [`validate_inheritance`]: CompiledGrammar::validate_inheritance
    pub fn try_compile_with_parent(
        rules: Vec<SourceAuthoredRule<'g>>,
        parent: &CompiledGrammar<'g>,
    ) -> Result<Self, Vec<GrammarSourceDiagnostic>> {
        let compiled = Self::compile_with_parent(rules, parent);
        let diagnostics = compiled.validate();
        if diagnostics.is_empty() {
            Ok(compiled)
        } else {
            Err(diagnostics)
        }
    }

    /// Composes named grammar sources in host order, from weakest to strongest.
    ///
    /// Each layer is checked against the result so far. An optional `extends`
    /// names a required earlier layer. Two layers can both extend the same base.
    /// In either case, `super` sees the composition directly before its author.
    /// Use [`Self::resolve_stack`] to follow only declared parent links.
    ///
    /// Returns the first invalid layer, including source diagnostics. Names
    /// must be unique. Rules share one namespace, including `local` helpers.
    /// The base alone is valid input.
    ///
    /// Pass references to reuse sources across grammars, e.g.
    /// `CompiledGrammar::compose(&base, [&color, &print])`. The sources
    /// must then outlive the grammar. Pass owned sources to move them in.
    pub fn compose<S>(
        base: S,
        layers: impl IntoIterator<Item = S>,
    ) -> Result<Self, GrammarInheritanceError<'g>>
    where
        S: Into<Cow<'g, ParsedGrammarSource<'g>>>,
    {
        let base = base.into();
        let name = Self::layer_name(&base, None)?;
        let mut grammar = Self::compile_inner(base.header, layer_rules(base));
        grammar.validate_layer(name)?;
        for source in layers {
            grammar.push_layer(source)?;
        }
        Ok(grammar)
    }

    /// Applies one named source above the current grammar, following the
    /// ordering and dependency rules of [`Self::compose`].
    ///
    /// Builds and validates the new effective rule table while retaining
    /// the previous layers. On error the grammar is unchanged. The source
    /// can be borrowed or moved independently of the previous layers.
    pub fn push_layer(
        &mut self,
        source: impl Into<Cow<'g, ParsedGrammarSource<'g>>>,
    ) -> Result<(), GrammarInheritanceError<'g>> {
        let source = source.into();
        let name = Self::layer_name(&source, Some(self))?;
        self.push_rules(source.header, layer_rules(source));
        if let Err(error) = self.validate_layer(name) {
            self.pop_layer();
            return Err(error);
        }
        Ok(())
    }

    /// Restores the previous compiled grammar without recompiling its rules.
    /// Returns `false` and leaves the grammar unchanged at the base.
    pub fn pop_layer(&mut self) -> bool {
        let Some(parent) = self.parent.take() else {
            return false;
        };
        *self = *parent;
        true
    }

    fn layer_name(
        source: &ParsedGrammarSource<'g>,
        previous: Option<&Self>,
    ) -> Result<&'g str, GrammarInheritanceError<'g>> {
        let ancestors = core::iter::successors(previous, |layer| layer.parent());
        let Some(name) = source.header.name else {
            return Err(GrammarInheritanceError::MissingGrammarName {
                index: ancestors.count(),
            });
        };
        let mut required = source.header.extends;
        for layer in ancestors {
            if layer.name() == Some(name) {
                return Err(GrammarInheritanceError::DuplicateGrammarName { name });
            }
            if layer.name() == required {
                required = None;
            }
        }
        if let Some(parent) = required {
            return Err(GrammarInheritanceError::MissingParent {
                grammar: name,
                parent,
            });
        }
        if !source.diagnostics.is_empty() {
            return Err(GrammarInheritanceError::ValidationFailed {
                grammar: name,
                diagnostics: source.diagnostics.clone(),
            });
        }
        Ok(name)
    }

    fn validate_layer(&self, name: &'g str) -> Result<(), GrammarInheritanceError<'g>> {
        let diagnostics = self.validate();
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(GrammarInheritanceError::ValidationFailed {
                grammar: name,
                diagnostics,
            })
        }
    }

    /// Resolves and compiles a stack of parsed grammar sources linked by
    /// `grammar <name>` and `extends <parent>` headers.
    ///
    /// Checks for missing grammar names, duplicate grammar names, missing
    /// parent grammars, inheritance cycles (including self-inheritance), source
    /// diagnostics, reference resolution, argument counts, and explicit
    /// `:=` / `+=` / `-=` targets. Returns compiled grammars in the same order as
    /// `sources`.
    pub fn resolve_stack(
        sources: &[ParsedGrammarSource<'g>],
    ) -> Result<Vec<Self>, GrammarInheritanceError<'g>> {
        let mut names = Vec::with_capacity(sources.len());
        for (index, source) in sources.iter().enumerate() {
            let Some(name) = source.header.name else {
                return Err(GrammarInheritanceError::MissingGrammarName { index });
            };
            if names.contains(&name) {
                return Err(GrammarInheritanceError::DuplicateGrammarName { name });
            }
            names.push(name);
        }

        let mut parent_indices = Vec::with_capacity(sources.len());
        for (index, source) in sources.iter().enumerate() {
            if let Some(parent_name) = source.header.extends {
                let Some(parent_index) =
                    names.iter().position(|candidate| *candidate == parent_name)
                else {
                    return Err(GrammarInheritanceError::MissingParent {
                        grammar: names[index],
                        parent: parent_name,
                    });
                };
                parent_indices.push(Some(parent_index));
            } else {
                parent_indices.push(None);
            }
        }

        // Detect inheritance cycles using 3-color DFS (0 = unvisited,
        // 1 = visiting, 2 = visited).
        let mut state = vec![0_u8; sources.len()];
        let mut stack = Vec::new();
        for start in 0..sources.len() {
            if state[start] != 0 {
                continue;
            }
            let mut cursor = Some(start);
            while let Some(node) = cursor {
                if state[node] == 1 {
                    let cycle_start = stack
                        .iter()
                        .position(|&entry| entry == node)
                        .expect("visiting node must be on DFS stack");
                    let mut chain: Vec<&'g str> =
                        stack[cycle_start..].iter().map(|&idx| names[idx]).collect();
                    chain.push(names[node]);
                    return Err(GrammarInheritanceError::InheritanceCycle { chain });
                }
                if state[node] == 2 {
                    break;
                }
                state[node] = 1;
                stack.push(node);
                cursor = parent_indices[node];
            }
            while let Some(done) = stack.pop() {
                state[done] = 2;
            }
        }

        for (index, source) in sources.iter().enumerate() {
            if !source.diagnostics.is_empty() {
                return Err(GrammarInheritanceError::ValidationFailed {
                    grammar: names[index],
                    diagnostics: source.diagnostics.clone(),
                });
            }
        }

        let mut compiled: Vec<Option<Self>> = vec![None; sources.len()];
        for index in 0..sources.len() {
            compile_stack_entry(index, sources, &names, &parent_indices, &mut compiled)?;
        }

        Ok(compiled
            .into_iter()
            .map(|entry| entry.expect("every stack entry was compiled"))
            .collect())
    }

    /// Resolves `sources` via [`Self::resolve_stack`] and returns the compiled
    /// grammar named `target`.
    ///
    /// Returns [`GrammarInheritanceError::UnknownGrammar`] if `target` is not
    /// present in `sources`.
    pub fn resolve_target(
        sources: &[ParsedGrammarSource<'g>],
        target: &'g str,
    ) -> Result<Self, GrammarInheritanceError<'g>> {
        let resolved = Self::resolve_stack(sources)?;
        resolved
            .into_iter()
            .find(|grammar| grammar.name() == Some(target))
            .ok_or(GrammarInheritanceError::UnknownGrammar { name: target })
    }

    /// Returns this layer's name and declared `extends` dependency.
    ///
    /// In host order the required layer can be further back than [`Self::parent`].
    /// Building from a rule list supplies no `extends` clause, even when a
    /// parent is passed to [`Self::compile_with_parent`].
    #[must_use]
    pub const fn header(&self) -> GrammarSourceHeader<'g> {
        self.header
    }

    /// Returns this grammar's declared name, if any.
    #[must_use]
    pub const fn name(&self) -> Option<&'g str> {
        self.header.name
    }

    /// Returns this compiled grammar with a declared name attached.
    #[must_use]
    pub const fn with_name(mut self, name: &'g str) -> Self {
        self.header.name = Some(name);
        self
    }

    /// Returns the previous composition state, which supplies `super`.
    /// Use [`Self::header`] to inspect the declared dependency.
    #[must_use]
    pub fn parent(&self) -> Option<&CompiledGrammar<'g>> {
        self.parent.as_deref()
    }

    /// Returns the inheritance chain from the base ancestor to `self`
    /// (`[base, ..., parent, self]`).
    #[must_use]
    pub fn inheritance_chain(&self) -> Vec<&CompiledGrammar<'g>> {
        let ancestors = core::iter::successors(Some(self), |grammar| grammar.parent());
        let mut chain = Vec::with_capacity(ancestors.clone().count());
        chain.extend(ancestors);
        chain.reverse();
        chain
    }

    /// Returns the grammar-wide trivia policy used for non-`raw` rules.
    #[must_use]
    pub const fn trivia_policy(&self) -> TriviaPolicy<'g> {
        self.trivia_policy
    }

    /// Returns this compiled grammar with an explicit [`TriviaPolicy`].
    #[must_use]
    pub const fn with_trivia_policy(mut self, policy: TriviaPolicy<'g>) -> Self {
        self.trivia_policy = policy;
        self
    }

    /// Iterates over effective rules in base-first order, borrowing each
    /// rule from the layer that supplied it.
    pub fn rules(&self) -> impl ExactSizeIterator<Item = &SourceAuthoredRule<'g>> {
        self.slots.iter().map(|&slot| self.resolve_slot(slot).0)
    }

    /// Returns this layer's original declarations in source order.
    #[must_use]
    pub fn direct_rules(&self) -> &[SourceAuthoredRule<'g>] {
        &self.direct
    }

    /// Looks up a declaration authored directly on this layer.
    #[must_use]
    pub fn direct_rule(&self, name: &str) -> Option<&SourceAuthoredRule<'g>> {
        let slot = self.slots[self.rule_id(name)?.0];
        (slot.depth == 0).then(|| &self.direct[slot.index])
    }

    pub(crate) fn action_at(&self, layer: NonZeroU32, name: &str) -> Option<&GrammarAction<'g>> {
        let depth = self.layer.get().checked_sub(layer.get())?;
        self.ancestor(depth)?.direct_rule(name)?.action.as_ref()
    }

    fn origins(&self, name: &str) -> &[Origin] {
        self.edits.get(name).map_or(&[], |edit| &edit.origins)
    }

    /// Returns explicitly labeled alternatives in matching order.
    ///
    /// Each label identifies its author, including across intervening edits.
    /// Explicit calls to other rules or `super` do not import their labels.
    #[must_use]
    pub fn named_alternatives(&self, name: &str) -> Vec<NamedAlternative<'_, 'g>> {
        let Some(id) = self.rule_id(name) else {
            return Vec::new();
        };
        self.named_branches(id).collect()
    }

    /// Identifies all top-level branches in matching order, even without
    /// labels or actions. An out-of-range slot yields no branches.
    ///
    /// Use [`Self::declaration`] and [`AlternativeId::index`] to inspect the
    /// original branch. A rule without a choice contributes one branch.
    pub fn alternative_ids(&self, id: RuleId) -> impl Iterator<Item = AlternativeId> + '_ {
        self.branches(id).map(|(id, _, _)| id)
    }

    fn branches(
        &self,
        id: RuleId,
    ) -> impl Iterator<Item = (AlternativeId, &RuleExpression<'g>, &Self)> {
        self.slots.get(id.0).into_iter().flat_map(move |&slot| {
            let (rule, owner) = self.resolve_slot(slot);
            let origins = owner.origins(rule.name);
            rule.expression
                .alternatives()
                .iter()
                .enumerate()
                .map(move |(position, branch)| {
                    let (author, direct, index) = match origins.get(position) {
                        Some(origin) => {
                            let author = owner.ancestor(origin.depth).expect("branch owner");
                            let source = author.rule_id(rule.name).expect("branch declaration");
                            (author, author.slots[source.0].index, origin.index)
                        }
                        None => (owner, slot.index, position),
                    };
                    let declaration = DeclarationId(author.first_id + direct);
                    (AlternativeId { declaration, index }, branch, author)
                })
        })
    }

    fn named_branches(&self, id: RuleId) -> impl Iterator<Item = NamedAlternative<'_, 'g>> {
        self.branches(id).filter_map(move |(id, branch, author)| {
            let (name, expression) = branch.labeled_branch()?;
            Some(NamedAlternative {
                id,
                name,
                expression,
                owner_depth: self.layer.get() - author.layer.get(),
                owner_grammar: author.name(),
            })
        })
    }

    /// Returns every effective rule in base-first order along with its
    /// inheritance resolution and owning-grammar provenance.
    #[must_use]
    pub fn effective_rules(&self) -> Vec<EffectiveRule<'_, 'g>> {
        self.slots
            .iter()
            .enumerate()
            .map(|(index, &slot)| self.build_effective_rule(RuleId(index), slot))
            .collect()
    }

    /// Looks up an effective rule by `name`, returning its resolution and
    /// owning-grammar provenance.
    #[must_use]
    pub fn effective_rule(&self, name: &str) -> Option<EffectiveRule<'_, 'g>> {
        self.effective_rule_by_id(self.rule_id(name)?)
    }

    /// Resolves a slot in this stack. Returns `None` for an out-of-range ID.
    #[must_use]
    pub fn effective_rule_by_id(&self, id: RuleId) -> Option<EffectiveRule<'_, 'g>> {
        Some(self.build_effective_rule(id, *self.slots.get(id.0)?))
    }

    /// Returns the original source declaration, including the selectors of
    /// a subtraction or the new branches of an extension. For the combined
    /// body, use [`Self::effective_rule_by_id`].
    #[must_use]
    pub fn declaration(&self, id: DeclarationId) -> Option<&SourceAuthoredRule<'g>> {
        let mut owner = self;
        while id.0 < owner.first_id {
            owner = owner.parent()?;
        }
        owner.direct.get(id.0 - owner.first_id)
    }

    fn build_effective_rule(&self, id: RuleId, slot: RuleSlot<'g>) -> EffectiveRule<'_, 'g> {
        let (rule, owner) = self.resolve_slot(slot);
        let declaration_id = DeclarationId(owner.first_id + slot.index);
        let owner_depth = slot.depth;
        let owner_grammar = owner.name();
        if owner_depth > 0 {
            return EffectiveRule {
                id,
                declaration_id,
                rule,
                resolution: EffectiveRuleResolution::Inherited,
                owner_depth,
                owner_grammar,
                overridden: None,
            };
        }
        let overridden = self.parent().and_then(|parent| {
            let previous = parent.slots[parent.rule_id(rule.name)?.0];
            let (parent_rule, author) = parent.resolve_slot(previous);
            Some(OverriddenRule {
                rule: parent_rule,
                owner_depth: previous.depth + 1,
                owner_grammar: author.name(),
            })
        });
        let resolution = if overridden.is_some() {
            EffectiveRuleResolution::Override
        } else {
            EffectiveRuleResolution::Direct
        };
        EffectiveRule {
            id,
            declaration_id,
            rule,
            resolution,
            owner_depth: 0,
            owner_grammar,
            overridden,
        }
    }

    /// Looks up the first rule with `name`, returning `None` when not found.
    #[must_use]
    pub fn rule(&self, name: &str) -> Option<&SourceAuthoredRule<'g>> {
        let slot = self.slots[self.rule_id(name)?.0];
        Some(self.resolve_slot(slot).0)
    }

    /// Finds the logical slot for a rule name, including inherited rules.
    #[must_use]
    pub fn rule_id(&self, name: &str) -> Option<RuleId> {
        let candidate = self.direct_index[bucket(name, self.direct_index.len())];
        if self
            .slots
            .get(candidate)
            .is_some_and(|slot| slot.name == name)
        {
            return Some(RuleId(candidate));
        }
        let key = name_prefix(name);
        let position = self.sorted_indices.partition_point(|&(prefix, index)| {
            prefix < key || (prefix == key && self.slots[index].name < name)
        });
        let &(_, index) = self.sorted_indices.get(position)?;
        (self.slots[index].name == name).then_some(RuleId(index))
    }

    fn resolve_slot(&self, slot: RuleSlot<'g>) -> (&SourceAuthoredRule<'g>, &Self) {
        let owner = self.ancestor(slot.depth).expect("rule owner");
        let direct = &owner.direct[slot.index];
        (owner.effective_body(direct), owner)
    }

    fn effective_body<'a>(
        &'a self,
        direct: &'a SourceAuthoredRule<'g>,
    ) -> &'a SourceAuthoredRule<'g> {
        self.edits
            .get(direct.name)
            // A later unchecked duplicate may have an edit with the same name.
            .filter(|edit| edit.effective.definition_kind == direct.definition_kind)
            .map_or(direct, |edit| &edit.effective)
    }

    /// Walks the parent chain `depth` levels and returns the resulting
    /// grammar (or `self` for `depth == 0`). Returns `None` when the
    /// chain is shorter than `depth`.
    fn ancestor(&self, depth: u32) -> Option<&CompiledGrammar<'g>> {
        let mut current = self;
        for _ in 0..depth {
            current = current.parent.as_deref()?;
        }
        Some(current)
    }

    /// Validates the targets and arity of overrides and choice edits.
    /// Subtraction requires existing labels and a nonempty result.
    /// A declaration using `=` must introduce a new name.
    #[must_use]
    pub fn validate_inheritance(&self) -> Vec<GrammarSourceDiagnostic> {
        let mut diagnostics = Vec::new();
        for rule in self.direct_rules() {
            let labels = self.named_alternatives(rule.name);
            if labels.iter().enumerate().any(|(i, branch)| {
                branch.owner_depth == 0
                    && labels[i + 1..]
                        .iter()
                        .any(|other| other.name == branch.name)
            }) {
                diagnostics.push(GrammarSourceDiagnostic::new(
                    rule.source_span,
                    GrammarSourceDiagnosticCode::DuplicateAlternative,
                ));
            }
            let target = self.parent().and_then(|parent| parent.rule(rule.name));
            let code = match target {
                Some(_) if rule.definition_kind == RuleDefinitionKind::Define => {
                    GrammarSourceDiagnosticCode::ImplicitOverride
                }
                Some(parent) if parent.params.len() != rule.params.len() => {
                    GrammarSourceDiagnosticCode::ParametricRuleArityMismatch
                }
                None if rule.definition_kind != RuleDefinitionKind::Define => {
                    GrammarSourceDiagnosticCode::UnknownSuperRule
                }
                _ => match self.edits.get(rule.name).and_then(|edit| edit.error) {
                    Some(error) => error,
                    None => continue,
                },
            };
            diagnostics.push(GrammarSourceDiagnostic::new(rule.source_span, code));
        }
        diagnostics
    }

    /// Checks inheritance, ordinary and parent references, and call arity.
    ///
    /// Every name must exist where the call was authored. Overrides preserve
    /// arity, and formal parameters shadow rule names.
    #[must_use]
    pub fn validate(&self) -> Vec<GrammarSourceDiagnostic> {
        let mut diagnostics = self.validate_inheritance();
        self.check_rules(true, &mut diagnostics);
        diagnostics
    }

    /// Checks the argument counts of calls to known rules, including bare
    /// references to parametric rules. Use [`Self::validate`] to also diagnose
    /// missing targets after grammar composition.
    #[must_use]
    pub fn validate_parametric_arity(&self) -> Vec<GrammarSourceDiagnostic> {
        let mut diagnostics = Vec::new();
        self.check_rules(false, &mut diagnostics);
        diagnostics
    }

    fn check_rules(&self, require_resolved: bool, diagnostics: &mut Vec<GrammarSourceDiagnostic>) {
        for &slot in &self.slots {
            let (rule, owner) = self.resolve_slot(slot);
            let origins = owner.origins(rule.name);
            if origins.is_empty() {
                owner
                    .lookup()
                    .validate_references(rule, require_resolved, diagnostics);
                continue;
            }
            for (branch, origin) in rule.expression.alternatives().iter().zip(origins) {
                let scope = owner.ancestor(origin.depth).expect("branch owner");
                let source = scope.direct_rule(rule.name).expect("branch source");
                scope
                    .lookup()
                    .check_expression(branch, source, require_resolved, diagnostics);
            }
        }
    }

    pub(crate) fn lookup(&self) -> RuleLookup<'_, 'g> {
        RuleLookup {
            rules: &self.direct,
            grammar: Some(self),
            trivia_policy: self.trivia_policy,
        }
    }
}

fn compile_stack_entry<'g>(
    index: usize,
    sources: &[ParsedGrammarSource<'g>],
    names: &[&'g str],
    parent_indices: &[Option<usize>],
    compiled: &mut [Option<CompiledGrammar<'g>>],
) -> Result<(), GrammarInheritanceError<'g>> {
    if compiled[index].is_some() {
        return Ok(());
    }
    let rules = sources[index].rules.clone();
    let mut grammar = if let Some(parent_index) = parent_indices[index] {
        compile_stack_entry(parent_index, sources, names, parent_indices, compiled)?;
        let parent = compiled[parent_index]
            .as_ref()
            .expect("parent was compiled first");
        CompiledGrammar::compile_with_parent(rules, parent)
    } else {
        CompiledGrammar::compile(rules)
    };
    grammar.header = sources[index].header;
    grammar.validate_layer(names[index])?;
    compiled[index] = Some(grammar);
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct RuleLookup<'a, 'g> {
    rules: &'a [SourceAuthoredRule<'g>],
    /// Compiled grammar this lookup belongs to. `None` for slice-mode
    /// lookups built from raw rule slices, which do not support
    /// inheritance (`Super`) since there is no parent chain.
    grammar: Option<&'a CompiledGrammar<'g>>,
    /// Active trivia-skipping policy for this grammar.
    trivia_policy: TriviaPolicy<'g>,
}

pub(crate) struct ResolvedRule<'a, 'g> {
    pub id: DeclarationId,
    pub first: First,
    pub rule: &'a SourceAuthoredRule<'g>,
    pub owner: RuleLookup<'a, 'g>,
    pub left_recursive: Option<bool>,
}

impl<'a, 'g> ResolvedRule<'a, 'g> {
    pub(crate) fn linked_body(&self) -> Option<&'a LinkedBody> {
        let owner = self.owner.grammar?;
        owner.linked[self.id.0 - owner.first_id].as_ref()
    }
}

impl<'a, 'g> RuleLookup<'a, 'g> {
    pub(crate) fn from_slice(rules: &'a [SourceAuthoredRule<'g>]) -> Self {
        Self {
            rules,
            grammar: None,
            trivia_policy: default_trivia_policy_for_rules(rules),
        }
    }

    pub(crate) const fn trivia_policy(self) -> TriviaPolicy<'g> {
        self.trivia_policy
    }

    pub(crate) fn rule(self, name: &str) -> Option<&'a SourceAuthoredRule<'g>> {
        match self.grammar {
            Some(grammar) => grammar.rule(name),
            None => self.rules.iter().find(|rule| rule.name == name),
        }
    }

    fn ancestor(self, depth: u32) -> Option<RuleLookup<'a, 'g>> {
        if depth == 0 {
            return Some(self);
        }
        self.grammar
            .and_then(|g| g.ancestor(depth))
            .map(|g| g.lookup())
    }

    pub(crate) fn origins(self, rule: &SourceAuthoredRule<'g>) -> &'a [Origin] {
        self.grammar
            .map_or(&[], |grammar| grammar.origins(rule.name))
    }

    pub(crate) fn action_layer(self, rule: &SourceAuthoredRule<'g>) -> Option<NonZeroU32> {
        rule.action.as_ref()?;
        Some(
            self.grammar
                .map_or(NonZeroU32::MIN, |grammar| grammar.layer),
        )
    }

    pub(crate) fn branch(self, origins: &[Origin], index: usize) -> Self {
        origins.get(index).map_or(self, |origin| {
            self.ancestor(origin.depth).expect("branch owner")
        })
    }

    pub(crate) fn parent(self) -> Option<RuleLookup<'a, 'g>> {
        self.grammar
            .and_then(|g| g.parent.as_deref())
            .map(|p| p.lookup())
    }

    /// Bind the name in its authoring grammar. Only local helpers retain
    /// that binding. Ordinary calls dispatch through the composed grammar.
    pub(crate) fn dispatch(self, entry: Self, name: &str) -> Self {
        if self.memo_scope() == entry.memo_scope()
            || self.rule(name).is_some_and(|rule| !rule.local)
        {
            entry
        } else {
            self
        }
    }

    /// Looks up the body, authoring scope and compiled left-recursion flag.
    /// Slice lookups defer the scan until a memo miss needs the body.
    pub(crate) fn resolve_rule(self, name: &str) -> Option<ResolvedRule<'a, 'g>> {
        let Some(grammar) = self.grammar else {
            let (index, rule) = self
                .rules
                .iter()
                .enumerate()
                .find(|(_, r)| r.name == name)?;
            return (rule.definition_kind != RuleDefinitionKind::Subtract).then_some(
                ResolvedRule {
                    id: DeclarationId(index),
                    first: First::ANY,
                    rule,
                    owner: self,
                    left_recursive: None,
                },
            );
        };
        self.resolve_call(grammar.rule_id(name)?, None)
    }

    pub(crate) fn resolve_call(
        self,
        RuleId(index): RuleId,
        lookahead: Option<&[u8]>,
    ) -> Option<ResolvedRule<'a, 'g>> {
        let grammar = self.grammar?;
        let slot = grammar.slots[index];
        if lookahead.is_some_and(|input| !slot.first.allows(input)) {
            return None;
        }
        let (rule, owner) = grammar.resolve_slot(slot);
        Some(ResolvedRule {
            id: DeclarationId(owner.first_id + slot.index),
            first: slot.first,
            rule,
            owner: owner.lookup(),
            left_recursive: Some(slot.left_recursive),
        })
    }

    pub(crate) fn validate_references(
        self,
        rule: &SourceAuthoredRule<'g>,
        require_resolved: bool,
        diagnostics: &mut Vec<GrammarSourceDiagnostic>,
    ) {
        if rule.definition_kind != RuleDefinitionKind::Subtract {
            self.check_expression(&rule.expression, rule, require_resolved, diagnostics);
        }
    }

    fn check_expression(
        self,
        expression: &RuleExpression<'g>,
        rule: &SourceAuthoredRule<'g>,
        require_resolved: bool,
        diagnostics: &mut Vec<GrammarSourceDiagnostic>,
    ) {
        use GrammarSourceDiagnosticCode as Code;
        expression.visit(&mut |expression| {
            let (target, arity, missing) = match expression {
                RuleExpression::Rule(name) if !rule.params.contains(name) => {
                    (self.rule(name), 0, Code::UnknownRule)
                }
                RuleExpression::Apply { rule, args } => {
                    (self.rule(rule), args.len(), Code::UnknownRule)
                }
                RuleExpression::Super(name) => (
                    self.parent().and_then(|parent| parent.rule(name)),
                    0,
                    Code::UnknownSuperRule,
                ),
                _ => return,
            };
            let code = match target {
                Some(target) if target.params.len() != arity => Code::ParametricRuleArityMismatch,
                None if require_resolved => missing,
                _ => return,
            };
            diagnostics.push(GrammarSourceDiagnostic::new(rule.source_span, code));
        });
    }

    pub(crate) fn memo_scope(self) -> usize {
        self.grammar.map_or_else(
            || self.rules.as_ptr().cast::<()>() as usize,
            |grammar| core::ptr::from_ref(grammar).cast::<()>() as usize,
        )
    }
}
