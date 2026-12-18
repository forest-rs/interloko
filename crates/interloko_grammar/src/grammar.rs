//! Authored grammar rules, annotations, compiled lookup tables, and inheritance.
//!
//! This module owns [`TRIVIA_RULE_NAME`], [`TriviaMode`], [`TriviaPolicy`],
//! [`RuleDefinitionKind`], [`RuleAnnotation`], [`SourceAuthoredRule`],
//! [`EffectiveRuleResolution`], [`OverriddenRule`], [`EffectiveRule`],
//! [`CompiledGrammar`], and the internal [`RuleLookup`] adapter used by the
//! matcher to resolve rules across single-slice and inherited grammars.

mod composition;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use composition::Edit;
pub(crate) use composition::Origin;
use core::fmt;

use crate::Span;
use crate::error::{GrammarInheritanceError, GrammarSourceDiagnostic, GrammarSourceDiagnosticCode};
use crate::expr::{GrammarAction, RuleExpression};
use crate::source::ParsedGrammarSource;

/// Conventional rule name used for grammar-authored trivia skipping.
///
/// When a grammar defines a rule named `trivia` (for example
/// `rule trivia raw = [\s] | hash-comment`), [`CompiledGrammar::compile`] and
/// the slice-taking matching entry points automatically select
/// [`TriviaPolicy::Rule("trivia")`](TriviaPolicy::Rule) unless the caller
/// overrides the policy explicitly via [`CompiledGrammar::with_trivia_policy`].
pub const TRIVIA_RULE_NAME: &str = "trivia";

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
    /// tracking are suspended, and matched trivia nodes are discarded rather
    /// than added to the parse tree. A nullable or cyclic trivia rule cannot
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

/// Read-only descriptor for one effective rule in a [`CompiledGrammar`].
///
/// Combines the resolved [`SourceAuthoredRule`] with its inheritance
/// provenance: whether the rule was introduced directly, inherited unchanged
/// from an ancestor, or overrides an ancestor's rule, together with the owning
/// grammar's depth and optional name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveRule<'a, 'g> {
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

/// A labeled branch and its origin in an effective rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct NamedAlternative<'a, 'g> {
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
    /// [`CompiledGrammar`] without re-serializing to `.grammar` source.
    #[must_use]
    pub fn new(name: &'g str, expression: RuleExpression<'g>) -> Self {
        Self {
            name,
            expression,
            action: None,
            excluded_text: Vec::new(),
            annotations: Vec::new(),
            source_span: Span::default(),
            trivia: TriviaMode::Default,
            local: false,
            params: Vec::new(),
            definition_kind: RuleDefinitionKind::Define,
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
/// index for O(log n) rule lookups instead of the linear scan used by the
/// slice-taking entry points.
///
/// Build once per grammar and reuse across many parses. The compiled form
/// borrows nothing extra from the parsed grammar source; it owns the rule
/// list and the sorted index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompiledGrammar<'g> {
    /// Declared grammar name (for example from `grammar X` or
    /// [`CompiledGrammar::compile_named`]).
    name: Option<&'g str>,
    /// Effective rules in base-first order: inherited rules keep their
    /// ancestor order (with overrides replacing them in-place), followed by
    /// newly introduced direct rules in declaration order.
    rules: Vec<SourceAuthoredRule<'g>>,
    /// Indices into `rules` for rules authored directly on this grammar,
    /// preserved in this grammar's original declaration order.
    direct_rule_indices: Vec<usize>,
    /// Indices into `rules`, sorted by `rules[i].name`. Ties (which only
    /// occur if a caller manually constructs duplicates outside the
    /// diagnostic-filtered [`parse_grammar_source_with_diagnostics`](crate::parse_grammar_source_with_diagnostics) path) are
    /// broken by original position so [`CompiledGrammar::rule`] still returns
    /// the first declaration to match the slice-based lookup behavior.
    sorted_indices: Vec<usize>,
    /// Previous composition state. Each branch uses its authoring
    /// layer for `local` helpers and `super`. Ordinary calls dispatch
    /// through the entry grammar.
    parent: Option<Box<CompiledGrammar<'g>>>,
    /// Parallel to `rules`: the inheritance depth at which each rule
    /// was originally authored. 0 means this grammar's own direct
    /// rule; 1 means the immediate parent; 2 means the grandparent;
    /// etc. The matcher uses this together with `parent` to switch
    /// the active lookup to the rule's authoring ancestor before
    /// running the rule body — so both ordinary inherited dispatch
    /// and `super` resolve through the right grammar scope.
    rule_owner_depths: Vec<u32>,
    /// Direct edits retain authored expressions separately from the resolved choices.
    edits: BTreeMap<&'g str, Edit<'g>>,
    /// Grammar-wide policy for skipping trivia in non-`raw` rules.
    trivia_policy: TriviaPolicy<'g>,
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
        Self::compile_inner(None, rules)
    }

    /// Builds a named compiled grammar from a rule list.
    ///
    /// Equivalent to [`Self::compile`] followed by [`Self::with_name`].
    #[must_use]
    pub fn compile_named(name: &'g str, rules: Vec<SourceAuthoredRule<'g>>) -> Self {
        Self::compile_inner(Some(name), rules)
    }

    fn standalone(
        mut rule: SourceAuthoredRule<'g>,
        edits: &mut BTreeMap<&'g str, Edit<'g>>,
    ) -> SourceAuthoredRule<'g> {
        if rule.definition_kind == RuleDefinitionKind::Subtract {
            let authored = rule.clone();
            rule.expression = RuleExpression::Choice(Vec::new());
            edits.insert(
                rule.name,
                Edit {
                    authored,
                    origins: Vec::new(),
                    error: Some(GrammarSourceDiagnosticCode::UnknownSuperRule),
                },
            );
        }
        rule
    }

    fn compile_inner(name: Option<&'g str>, rules: Vec<SourceAuthoredRule<'g>>) -> Self {
        let mut edits = BTreeMap::new();
        let rules: Vec<_> = rules
            .into_iter()
            .map(|rule| Self::standalone(rule, &mut edits))
            .collect();
        let trivia_policy = default_trivia_policy_for_rules(&rules);
        let direct_rule_indices: Vec<usize> = (0..rules.len()).collect();
        let mut sorted_indices: Vec<usize> = (0..rules.len()).collect();
        sorted_indices.sort_by(|&a, &b| rules[a].name.cmp(rules[b].name).then(a.cmp(&b)));
        let rule_owner_depths = vec![0; rules.len()];
        Self {
            name,
            rules,
            direct_rule_indices,
            sorted_indices,
            parent: None,
            edits,
            rule_owner_depths,
            trivia_policy,
        }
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
        grammar.push_rules(None, rules);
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

    fn push_rules(&mut self, name: Option<&'g str>, rules: Vec<SourceAuthoredRule<'g>>) {
        let parent = &*self;
        let trivia_policy = if rules.iter().any(|rule| rule.name == TRIVIA_RULE_NAME) {
            TriviaPolicy::Rule(TRIVIA_RULE_NAME)
        } else {
            parent.trivia_policy
        };
        // Keep effective rules in base-first order (overrides replace the
        // parent's slot in-place; new direct rules are appended in child
        // declaration order) while preserving `direct_rule_indices` in the
        // child's own declaration order.
        let mut edits = BTreeMap::new();
        let mut merged = Vec::with_capacity(parent.rules.len() + rules.len());
        let mut depths = Vec::with_capacity(parent.rules.len() + rules.len());
        let mut child_rules: Vec<Option<SourceAuthoredRule<'g>>> =
            rules.into_iter().map(Some).collect();
        let mut direct_rule_indices = vec![0_usize; child_rules.len()];

        for (parent_index, parent_rule) in parent.rules.iter().enumerate() {
            if let Some((child_index, slot)) =
                child_rules.iter_mut().enumerate().find(|(_, item)| {
                    item.as_ref()
                        .is_some_and(|rule| rule.name == parent_rule.name)
                })
            {
                let mut child_rule = slot.take().expect("matched child rule is present");
                if matches!(
                    child_rule.definition_kind,
                    RuleDefinitionKind::Extend | RuleDefinitionKind::Subtract
                ) {
                    let (effective, edit) = parent.compose_choice(
                        child_rule,
                        parent_rule,
                        parent.rule_owner_depths[parent_index],
                    );
                    edits.insert(effective.name, edit);
                    child_rule = effective;
                }
                direct_rule_indices[child_index] = merged.len();
                merged.push(child_rule);
                depths.push(0);
            } else {
                merged.push(parent_rule.clone());
                depths.push(parent.rule_owner_depths[parent_index] + 1);
            }
        }
        for (child_index, slot) in child_rules.into_iter().enumerate() {
            if let Some(child_rule) = slot {
                direct_rule_indices[child_index] = merged.len();
                merged.push(Self::standalone(child_rule, &mut edits));
                depths.push(0);
            }
        }

        let mut sorted_indices: Vec<usize> = (0..merged.len()).collect();
        sorted_indices.sort_by(|&a, &b| merged[a].name.cmp(merged[b].name).then(a.cmp(&b)));
        let child = Self {
            name,
            rules: merged,
            direct_rule_indices,
            sorted_indices,
            parent: None,
            rule_owner_depths: depths,
            edits,
            trivia_policy,
        };
        let previous = core::mem::replace(self, child);
        self.parent = Some(Box::new(previous));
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
    pub fn compose(
        base: ParsedGrammarSource<'g>,
        layers: impl IntoIterator<Item = ParsedGrammarSource<'g>>,
    ) -> Result<Self, GrammarInheritanceError<'g>> {
        let name = Self::layer_name(&base, None)?;
        let mut grammar = Self::compile_named(name, base.rules);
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
    /// the previous layers. On error the grammar is unchanged.
    pub fn push_layer(
        &mut self,
        source: ParsedGrammarSource<'g>,
    ) -> Result<(), GrammarInheritanceError<'g>> {
        let name = Self::layer_name(&source, Some(self))?;
        self.push_rules(Some(name), source.rules);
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
            if layer.name == Some(name) {
                return Err(GrammarInheritanceError::DuplicateGrammarName { name });
            }
            if layer.name == required {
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
            .find(|grammar| grammar.name == Some(target))
            .ok_or(GrammarInheritanceError::UnknownGrammar { name: target })
    }

    /// Returns this grammar's declared name, if any.
    #[must_use]
    pub const fn name(&self) -> Option<&'g str> {
        self.name
    }

    /// Returns this compiled grammar with a declared name attached.
    #[must_use]
    pub const fn with_name(mut self, name: &'g str) -> Self {
        self.name = Some(name);
        self
    }

    /// Returns the immediate parent grammar, if this grammar extends another.
    #[must_use]
    pub fn parent(&self) -> Option<&CompiledGrammar<'g>> {
        self.parent.as_deref()
    }

    /// Returns the inheritance chain from the base ancestor to `self`
    /// (`[base, ..., parent, self]`).
    #[must_use]
    pub fn inheritance_chain(&self) -> Vec<&CompiledGrammar<'g>> {
        let mut chain = Vec::new();
        let mut current = Some(self);
        while let Some(grammar) = current {
            chain.push(grammar);
            current = grammar.parent.as_deref();
        }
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

    /// Returns the effective rule list in base-first order.
    #[must_use]
    pub fn rules(&self) -> &[SourceAuthoredRule<'g>] {
        &self.rules
    }

    /// Returns only the rules authored directly on this grammar, in this
    /// grammar's declaration order.
    #[must_use]
    pub fn direct_rules(&self) -> Vec<&SourceAuthoredRule<'g>> {
        self.direct_rule_indices
            .iter()
            .map(|&index| self.authored(&self.rules[index]))
            .collect()
    }

    /// Looks up a rule authored directly on this grammar, returning `None` if
    /// the rule is absent or only inherited from an ancestor.
    #[must_use]
    pub fn direct_rule(&self, name: &str) -> Option<&SourceAuthoredRule<'g>> {
        let (rule, depth) = self.rule_with_depth(name)?;
        (depth == 0).then(|| self.authored(rule))
    }

    fn authored<'a>(&'a self, rule: &'a SourceAuthoredRule<'g>) -> &'a SourceAuthoredRule<'g> {
        self.edits
            .get(rule.name)
            .filter(|edit| edit.authored.definition_kind == rule.definition_kind)
            .map_or(rule, |edit| &edit.authored)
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
        let Some((rule, depth)) = self.rule_with_depth(name) else {
            return Vec::new();
        };
        self.named_branches(rule, depth).collect()
    }

    fn named_branches<'a>(
        &'a self,
        rule: &'a SourceAuthoredRule<'g>,
        depth: u32,
    ) -> impl Iterator<Item = NamedAlternative<'a, 'g>> {
        let origins = self.ancestor(depth).expect("rule owner").origins(rule.name);
        rule.expression
            .alternatives()
            .iter()
            .enumerate()
            .filter_map(move |(index, branch)| {
                let (name, expression) = branch.labeled_branch()?;
                let owner_depth = depth + origins.get(index).map_or(0, |origin| origin.depth);
                Some(NamedAlternative {
                    name,
                    expression,
                    owner_depth,
                    owner_grammar: self.ancestor(owner_depth).and_then(Self::name),
                })
            })
    }

    /// Returns every effective rule in base-first order along with its
    /// inheritance resolution and owning-grammar provenance.
    #[must_use]
    pub fn effective_rules(&self) -> Vec<EffectiveRule<'_, 'g>> {
        self.rules
            .iter()
            .zip(self.rule_owner_depths.iter().copied())
            .map(|(rule, owner_depth)| self.build_effective_rule(rule, owner_depth))
            .collect()
    }

    /// Looks up an effective rule by `name`, returning its resolution and
    /// owning-grammar provenance.
    #[must_use]
    pub fn effective_rule(&self, name: &str) -> Option<EffectiveRule<'_, 'g>> {
        let (rule, owner_depth) = self.rule_with_depth(name)?;
        Some(self.build_effective_rule(rule, owner_depth))
    }

    fn build_effective_rule<'a>(
        &'a self,
        rule: &'a SourceAuthoredRule<'g>,
        owner_depth: u32,
    ) -> EffectiveRule<'a, 'g> {
        let owner_grammar = self.ancestor(owner_depth).and_then(Self::name);
        if owner_depth > 0 {
            return EffectiveRule {
                rule,
                resolution: EffectiveRuleResolution::Inherited,
                owner_depth,
                owner_grammar,
                overridden: None,
            };
        }
        let overridden = self.parent.as_deref().and_then(|parent| {
            let (parent_rule, parent_depth) = parent.rule_with_depth(rule.name)?;
            let overridden_depth = parent_depth + 1;
            let overridden_grammar = self.ancestor(overridden_depth).and_then(Self::name);
            Some(OverriddenRule {
                rule: parent_rule,
                owner_depth: overridden_depth,
                owner_grammar: overridden_grammar,
            })
        });
        let resolution = if overridden.is_some() {
            EffectiveRuleResolution::Override
        } else {
            EffectiveRuleResolution::Direct
        };
        EffectiveRule {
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
        self.rule_with_depth(name).map(|(rule, _)| rule)
    }

    /// Like [`rule`] but also returns the inheritance depth at which
    /// the rule was originally authored. The matcher uses the depth to
    /// route `super` references to the rule's authoring ancestor.
    ///
    /// [`rule`]: CompiledGrammar::rule
    fn rule_with_depth(&self, name: &str) -> Option<(&SourceAuthoredRule<'g>, u32)> {
        let rules = self.rules.as_slice();
        let indices = self.sorted_indices.as_slice();
        let position = indices.partition_point(|&idx| rules[idx].name < name);
        indices.get(position).and_then(|&idx| {
            let rule = &rules[idx];
            (rule.name == name).then_some((rule, self.rule_owner_depths[idx]))
        })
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
        for (rule, depth) in self.rules.iter().zip(&self.rule_owner_depths) {
            let owner = self
                .ancestor(*depth)
                .expect("effective rule has an authoring grammar");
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
            rules: &self.rules,
            sorted_indices: Some(&self.sorted_indices),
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
    let grammar = if let Some(parent_index) = parent_indices[index] {
        compile_stack_entry(parent_index, sources, names, parent_indices, compiled)?;
        let parent = compiled[parent_index]
            .as_ref()
            .expect("parent was compiled first");
        CompiledGrammar::compile_named_with_parent(names[index], rules, parent)
    } else {
        CompiledGrammar::compile_named(names[index], rules)
    };
    grammar.validate_layer(names[index])?;
    compiled[index] = Some(grammar);
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct RuleLookup<'a, 'g> {
    rules: &'a [SourceAuthoredRule<'g>],
    sorted_indices: Option<&'a [usize]>,
    /// Compiled grammar this lookup belongs to. `None` for slice-mode
    /// lookups built from raw rule slices, which do not support
    /// inheritance (`Super`) since there is no parent chain.
    grammar: Option<&'a CompiledGrammar<'g>>,
    /// Active trivia-skipping policy for this grammar.
    trivia_policy: TriviaPolicy<'g>,
}

impl<'a, 'g> RuleLookup<'a, 'g> {
    pub(crate) fn from_slice(rules: &'a [SourceAuthoredRule<'g>]) -> Self {
        Self {
            rules,
            sorted_indices: None,
            grammar: None,
            trivia_policy: default_trivia_policy_for_rules(rules),
        }
    }

    pub(crate) const fn trivia_policy(self) -> TriviaPolicy<'g> {
        self.trivia_policy
    }

    pub(crate) fn rule(self, name: &str) -> Option<&'a SourceAuthoredRule<'g>> {
        self.rule_with_depth(name).map(|(rule, _)| rule)
    }

    fn rule_with_depth(self, name: &str) -> Option<(&'a SourceAuthoredRule<'g>, u32)> {
        if let Some(grammar) = self.grammar {
            grammar.rule_with_depth(name)
        } else if let Some(indices) = self.sorted_indices {
            let position = indices.partition_point(|&idx| self.rules[idx].name < name);
            indices.get(position).and_then(|&idx| {
                let rule = &self.rules[idx];
                (rule.name == name).then_some((rule, 0))
            })
        } else {
            self.rules
                .iter()
                .find(|rule| rule.name == name)
                .map(|rule| (rule, 0))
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
        if core::ptr::eq(self.rules, entry.rules) || self.rule(name).is_some_and(|rule| !rule.local)
        {
            entry
        } else {
            self
        }
    }

    /// Resolves `name` to its rule definition and the lookup scope
    /// the rule was authored in. Both `Rule` dispatch and parametric
    /// `Apply` go through this helper so the "switch active lookup
    /// to the rule's authoring ancestor" invariant cannot drift
    /// between call sites.
    ///
    /// Panics when [`CompiledGrammar::rule_owner_depths`] records a
    /// depth that the parent chain cannot satisfy — that would mean
    /// a kernel invariant was broken at compile time, not that the
    /// caller passed bad data. Returning `None` is reserved for the
    /// "name not found" case.
    pub(crate) fn resolve_rule(
        self,
        name: &str,
    ) -> Option<(&'a SourceAuthoredRule<'g>, RuleLookup<'a, 'g>)> {
        let (rule, depth) = self.rule_with_depth(name)?;
        if self.grammar.is_none() && rule.definition_kind == RuleDefinitionKind::Subtract {
            return None;
        }
        let active = self
            .ancestor(depth)
            .expect("rule_owner_depths invariant: ancestor must exist for any recorded depth");
        Some((rule, active))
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
