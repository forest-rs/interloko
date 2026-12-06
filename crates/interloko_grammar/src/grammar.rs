//! Authored grammar rules, annotations, compiled lookup tables, and inheritance.
//!
//! This module owns [`TRIVIA_RULE_NAME`], [`TriviaMode`], [`TriviaPolicy`],
//! [`RuleAnnotation`], [`SourceAuthoredRule`], [`CompiledGrammar`], and the
//! internal [`RuleLookup`] adapter used by the matcher to resolve rules across
//! single-slice and inherited grammars.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::Span;
use crate::error::{GrammarSourceDiagnostic, GrammarSourceDiagnosticCode};
use crate::expr::{GrammarAction, RuleExpression, walk_apply_nodes};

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

/// A rule parsed from grammar source.
///
/// [`parse_grammar_source`](crate::parse_grammar_source) returns a list of these. Pass that list to
/// [`interpret_region`](crate::interpret_region) or [`interpret_rule_error`](crate::interpret_rule_error) to match input. Callers may
/// adjust policy fields, such as [`SourceAuthoredRule::excluded_text`], before
/// interpreting.
///
/// Marked `#[non_exhaustive]` so future kernel commits can add per-rule
/// policy fields (such as trivia mode) without forcing a breaking change.
/// Construct values via [`parse_grammar_source`](crate::parse_grammar_source) and tweak through provided
/// builder methods.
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
    /// matcher does not execute it.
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
    /// Formal parameter names for a parametric rule definition.
    ///
    /// Surface syntax: `rule list-of<elem, sep> = ...`. Each parameter
    /// is a name that, when referenced as a [`RuleExpression::Rule`]
    /// inside the body, is substituted with the argument supplied by
    /// the invoking [`RuleExpression::Apply`]. Empty for non-parametric
    /// rules.
    pub params: Vec<&'g str>,
}

impl<'g> SourceAuthoredRule<'g> {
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
    rules: Vec<SourceAuthoredRule<'g>>,
    /// Indices into `rules`, sorted by `rules[i].name`. Ties (which only
    /// occur if a caller manually constructs duplicates outside the
    /// diagnostic-filtered [`parse_grammar_source_with_diagnostics`](crate::parse_grammar_source_with_diagnostics) path) are
    /// broken by original position so [`CompiledGrammar::rule`] still returns
    /// the first declaration to match the slice-based lookup behavior.
    sorted_indices: Vec<usize>,
    /// Parent grammar in the inheritance chain, set by
    /// [`CompiledGrammar::compile_with_parent`]. Used by the matcher
    /// to route every inherited rule dispatch to the rule's
    /// authoring ancestor — both ordinary `Rule(...)` lookups and
    /// explicit [`RuleExpression::Super`] references walk this chain
    /// via `ancestor()` so a rule body always runs in the grammar
    /// that authored it.
    parent: Option<Box<CompiledGrammar<'g>>>,
    /// Parallel to `rules`: the inheritance depth at which each rule
    /// was originally authored. 0 means this grammar's own direct
    /// rule; 1 means the immediate parent; 2 means the grandparent;
    /// etc. The matcher uses this together with `parent` to switch
    /// the active lookup to the rule's authoring ancestor before
    /// running the rule body — so both ordinary inherited dispatch
    /// and `super` resolve through the right grammar scope.
    rule_owner_depths: Vec<u32>,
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
        let trivia_policy = default_trivia_policy_for_rules(&rules);
        let mut sorted_indices: Vec<usize> = (0..rules.len()).collect();
        sorted_indices.sort_by(|&a, &b| rules[a].name.cmp(rules[b].name).then(a.cmp(&b)));
        let rule_owner_depths = vec![0; rules.len()];
        Self {
            rules,
            sorted_indices,
            parent: None,
            rule_owner_depths,
            trivia_policy,
        }
    }

    /// Builds a compiled grammar that inherits from `parent`.
    ///
    /// Child rules take precedence over parent rules with the same name
    /// (override). Parent rules that aren't overridden are included so
    /// that references from child bodies resolve through the chain.
    /// The parent itself is cloned in flattened form; further-up
    /// ancestors are already merged into `parent` if it was itself built
    /// via `compile_with_parent`.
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
    /// arguments). The recommended workflow is:
    ///
    /// 1. Parse source with [`parse_grammar_source_full`](crate::parse_grammar_source_full) or
    ///    [`parse_grammar_source_with_diagnostics`](crate::parse_grammar_source_with_diagnostics); source-time
    ///    diagnostics already catch arity mismatches for parametric
    ///    rules defined in the same source.
    /// 2. Build the compiled form with this method, or with
    ///    [`try_compile_with_parent`] if the caller wants inherited
    ///    arity mismatches to surface as errors at compile time.
    /// 3. Optionally run [`validate_parametric_arity`] against the
    ///    compiled grammar before interpreting, to catch cross-grammar
    ///    issues this method skipped.
    ///
    /// [`try_compile_with_parent`]: CompiledGrammar::try_compile_with_parent
    /// [`validate_parametric_arity`]: CompiledGrammar::validate_parametric_arity
    #[must_use]
    pub fn compile_with_parent(
        rules: Vec<SourceAuthoredRule<'g>>,
        parent: &CompiledGrammar<'g>,
    ) -> Self {
        let trivia_policy = if rules.iter().any(|rule| rule.name == TRIVIA_RULE_NAME) {
            TriviaPolicy::Rule(TRIVIA_RULE_NAME)
        } else {
            parent.trivia_policy
        };
        // Child's own rules are at depth 0 (authored in this grammar).
        // Parent rules not overridden by the child are flattened in
        // for fast `Rule(name)` lookup; their depth is `parent's
        // depth for that rule + 1`, so the matcher can route `super`
        // references inside the inherited body to the rule's
        // authoring ancestor rather than to the child's parent.
        let mut merged = rules;
        let mut depths = vec![0_u32; merged.len()];
        for (parent_index, parent_rule) in parent.rules.iter().enumerate() {
            if !merged.iter().any(|rule| rule.name == parent_rule.name) {
                merged.push(parent_rule.clone());
                depths.push(parent.rule_owner_depths[parent_index] + 1);
            }
        }
        let mut sorted_indices: Vec<usize> = (0..merged.len()).collect();
        sorted_indices.sort_by(|&a, &b| merged[a].name.cmp(merged[b].name).then(a.cmp(&b)));
        Self {
            rules: merged,
            sorted_indices,
            parent: Some(Box::new(parent.clone())),
            rule_owner_depths: depths,
            trivia_policy,
        }
    }

    /// Strict variant of [`compile_with_parent`] that runs
    /// [`validate_parametric_arity`] on the merged grammar and returns
    /// the diagnostics as an `Err` instead of producing a possibly
    /// inconsistent grammar.
    ///
    /// Returns `Ok(compiled)` when the merged grammar passes all
    /// post-compile validations the kernel currently runs (today: only
    /// parametric arity). Returns `Err(diagnostics)` when at least one
    /// validation failed; callers can render the diagnostics and refuse
    /// to interpret.
    ///
    /// Use this when the caller cannot tolerate silently degraded
    /// interpretation of an inherited grammar. Prefer the infallible
    /// [`compile_with_parent`] when the caller wants to inspect a
    /// grammar that may be in-progress.
    ///
    /// [`compile_with_parent`]: CompiledGrammar::compile_with_parent
    /// [`validate_parametric_arity`]: CompiledGrammar::validate_parametric_arity
    pub fn try_compile_with_parent(
        rules: Vec<SourceAuthoredRule<'g>>,
        parent: &CompiledGrammar<'g>,
    ) -> Result<Self, Vec<GrammarSourceDiagnostic>> {
        let compiled = Self::compile_with_parent(rules, parent);
        let diagnostics = compiled.validate_parametric_arity();
        if diagnostics.is_empty() {
            Ok(compiled)
        } else {
            Err(diagnostics)
        }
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

    /// Returns the underlying rule list in its original declaration order.
    #[must_use]
    pub fn rules(&self) -> &[SourceAuthoredRule<'g>] {
        &self.rules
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

    /// Returns arity-mismatch diagnostics for every parametric Apply
    /// invocation in the grammar whose target is part of this compiled
    /// rule set.
    ///
    /// Source-time validation (`parse_grammar_source_with_diagnostics`)
    /// already catches arity mismatches whose target is declared in the
    /// same source. Run this after [`compile_with_parent`] to surface
    /// cross-grammar arity mismatches that the source-time pass had to
    /// skip because the target rule lived in the parent. Invocations
    /// whose target is not present in the merged rule set are still
    /// skipped here — the reference is unresolved and will surface as
    /// a normal parse-time rule-lookup failure.
    ///
    /// Use [`try_compile_with_parent`] when the caller wants this check
    /// to run automatically and fail closed instead of returning a
    /// possibly inconsistent grammar.
    ///
    /// [`compile_with_parent`]: CompiledGrammar::compile_with_parent
    /// [`try_compile_with_parent`]: CompiledGrammar::try_compile_with_parent
    #[must_use]
    pub fn validate_parametric_arity(&self) -> Vec<GrammarSourceDiagnostic> {
        let mut diagnostics = Vec::new();
        for rule in &self.rules {
            walk_apply_nodes(&rule.expression, &mut |target, args| {
                if let Some(declared) = self.rule(target)
                    && declared.params.len() != args.len()
                {
                    diagnostics.push(GrammarSourceDiagnostic::new(
                        rule.source_span,
                        GrammarSourceDiagnosticCode::ParametricRuleArityMismatch,
                    ));
                }
            });
        }
        diagnostics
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

    pub(crate) fn parent(self) -> Option<RuleLookup<'a, 'g>> {
        self.grammar
            .and_then(|g| g.parent.as_deref())
            .map(|p| p.lookup())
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
        let active = self
            .ancestor(depth)
            .expect("rule_owner_depths invariant: ancestor must exist for any recorded depth");
        Some((rule, active))
    }

    pub(crate) fn memo_scope(self) -> usize {
        self.grammar.map_or_else(
            || self.rules.as_ptr().cast::<()>() as usize,
            |grammar| core::ptr::from_ref(grammar).cast::<()>() as usize,
        )
    }
}
