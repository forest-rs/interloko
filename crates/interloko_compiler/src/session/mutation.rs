//! Live session mutations, annotation previews, rewind/replay, and source-form provenance.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::annotation::{
    self, AnnotationSite, AnnotationTarget, DecisionSnapshot, SourceEdit, TypingDelta,
};
use crate::diagnostic::{Diagnostic, DiagnosticCode};
use crate::grammar_frontend::{
    self, FrontendForm, FrontendFormKind, GrammarActivation, GrammarDiagnosticFact,
    GrammarParseReport, GrammarRuleApplication,
};
use crate::identity::{DefinitionId, SyntaxNodeId};
use crate::incremental::QueryArtifact;
use crate::runtime as runtime_bridge;
use crate::syntax::{CstElement, CstKind, CstNode, Span, SyntaxTree, TokenKind};
use crate::{sem, typing};
use interloko_runtime::RuntimeLayoutError;

use super::*;

/// A structured EOP mutation request applied to a [`SessionArtifacts`].
///
/// Mutations are source edits: each is recorded in the mutation log, and
/// rewind and replay rebuild from them. Policies (the typing configuration
/// and the codegen policy) are session inputs, not mutations. Future slices
/// may extend the enum with `RetractMethod`, `EditBody`, `DefineClass`, and
/// others; each new variant should compose cleanly with the existing
/// affordance surface.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionMutation {
    /// Add a new method to an existing generic. `method_source` is a full
    /// Loko `define method ...; end;` clause; it is parsed immediately
    /// through the ordinary parser and the resulting AST method is appended
    /// to the session's AST before a full recompute. The named generic in
    /// the source must match `generic` after resolution.
    AddMethod {
        /// Target generic the new method specializes.
        generic: sem::GenericFunctionId,
        /// Loko `define method ...; end;` source text for the inserted method.
        method_source: String,
    },
    /// Write `type_source` as the type annotation of `target`, replacing
    /// any annotation already written there. The edited source is compiled
    /// as a candidate and swapped in only when it compiles without new
    /// errors; the outcome reports which typing decisions changed.
    ///
    /// Annotating a method parameter changes its specializer, so the method
    /// handles different calls and its definition id changes with it.
    Annotate {
        /// The parameter, `let` binding, or result to annotate.
        target: AnnotationTarget,
        /// The type as source would spell it, such as `<integer>`,
        /// `class <shape>`, `callable(<integer>) => <circle>`, or, for a
        /// result, `(<integer>, <integer>)`.
        type_source: String,
    },
}

/// What an applied [`SessionMutation`] changed.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MutationEffect {
    /// [`SessionMutation::AddMethod`] inserted this method. In this slice
    /// the runtime layout's method id is the same value because the layout
    /// is derived 1:1 from sem method ordering.
    InsertedMethod(sem::MethodId),
    /// [`SessionMutation::Annotate`] wrote an annotation.
    Annotated(alloc::boxed::Box<AnnotationOutcome>),
}

/// One fix a strict error suggests, as the workbench offers it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StrictFixOffer {
    /// The fix.
    pub fix: typing::StrictFix,
    /// The fix in source terms, such as `annotate parameter s as
    /// <circle>`.
    pub description: String,
    /// The annotation the fix writes, as a [`SessionMutation::Annotate`]
    /// takes it: its target and type source. `None` for a fix no mutation
    /// makes yet, such as sealing a class or writing an `as`.
    pub annotation: Option<(AnnotationTarget, String)>,
}

/// What an annotation changed, or would change when previewed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnnotationOutcome {
    /// The target as requested.
    pub target: AnnotationTarget,
    /// The target in the edited source. Differs from [`Self::target`] only
    /// when annotating a method parameter changed the method's definition
    /// id.
    pub annotated: AnnotationTarget,
    /// The annotation the edit replaced, or `None` when the type was
    /// inferred.
    pub previous: Option<String>,
    /// The source edit, in the coordinates of the source before it.
    pub edit: SourceEdit,
    /// Which typing decisions changed verdict, severity, or codegen.
    pub delta: TypingDelta,
}

/// Successful outcome of [`SessionArtifacts::apply_mutation`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MutationOutcome {
    /// Per-session monotonic mutation id assigned when this mutation is
    /// applied. Matches the `sequence` carried by the inserted method's
    /// [`sem::MethodOrigin::Session`].
    pub mutation_id: u32,
    /// What the mutation changed.
    pub effect: MutationEffect,
    /// Query artifacts that the dependency graph identifies as touched by
    /// this mutation. This is precise impact reporting, not a record of
    /// what was reused from cache; per-method artifacts for unrelated
    /// methods are deliberately absent.
    pub affected_artifacts: Vec<QueryArtifact>,
    /// How the candidate was produced and applied. This slice always reports
    /// [`RecomputeStrategy::FullCandidateRebuild`]; a future slice that
    /// actually skips work through the incremental query cache will
    /// introduce additional variants.
    pub recompute_strategy: RecomputeStrategy,
}

impl MutationOutcome {
    /// The method an add-method mutation inserted.
    #[must_use]
    pub const fn inserted_method(&self) -> Option<sem::MethodId> {
        match &self.effect {
            MutationEffect::InsertedMethod(method) => Some(*method),
            MutationEffect::Annotated(_) => None,
        }
    }

    /// What an annotate mutation changed.
    #[must_use]
    pub fn annotation(&self) -> Option<&AnnotationOutcome> {
        match &self.effect {
            MutationEffect::Annotated(outcome) => Some(outcome),
            MutationEffect::InsertedMethod(_) => None,
        }
    }
}

/// One successful mutation as recorded in the session's mutation log.
///
/// The log is the single source of truth for session-mutation provenance.
/// Entries appear in application order. An entry's `mutation_id` equals the
/// `sequence` carried by the inserted method's
/// [`sem::MethodOrigin::Session`]; it is *not* in general equal to the
/// entry's position in the log. Mutation ids are stable session event ids,
/// so a rewind that drops a tail entry leaves a permanent gap in the
/// numbering of subsequent entries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppliedMutation {
    /// Per-session monotonic mutation id assigned when this mutation was
    /// applied. Matches `outcome.mutation_id`; surfaced on the wrapper so
    /// callers can identify the entry without descending into the outcome.
    pub mutation_id: u32,
    /// Original [`SessionMutation`] request that produced this entry.
    pub request: SessionMutation,
    /// Outcome returned by [`SessionArtifacts::apply_mutation`] for this
    /// entry.
    pub outcome: MutationOutcome,
}

/// How the post-mutation artifacts were produced.
///
/// The field on [`MutationOutcome`] reports the strategy honestly. CLI and
/// EOP wording should not surface cache-reuse claims until a variant that
/// actually delivers reuse exists.
#[non_exhaustive]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RecomputeStrategy {
    /// The candidate was built by recompiling the appended source from
    /// scratch and atomically swapped in. No cached query results were
    /// reused.
    FullCandidateRebuild,
}

/// Structured failure returned by [`SessionArtifacts::apply_mutation`].
///
/// On every variant the session is left in its pre-mutation state with no
/// partial updates visible. Construction is via candidate-and-swap: a
/// candidate set of artifacts is built and validated before any field on
/// the live session is replaced.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum MutationError {
    /// The mutation source did not parse, or its surface AST has structural
    /// errors. Carries the diagnostics added by the candidate compile.
    ParseFailed {
        /// New diagnostics introduced by the candidate compile.
        diagnostics: Vec<Diagnostic>,
    },
    /// The mutation source parsed but no new method definition appeared in
    /// the candidate AST. The most common cause is a `method_source` that
    /// is not a `define method` clause.
    NotAMethodDefinition,
    /// The target generic id is not present in the current sem module.
    UnknownGeneric {
        /// Generic id supplied by the caller.
        generic: sem::GenericFunctionId,
    },
    /// The parsed method names a different generic than the target id.
    GenericNameMismatch {
        /// Target generic id supplied by the caller.
        generic: sem::GenericFunctionId,
        /// Generic name resolved from the target id.
        expected: String,
        /// Generic name parsed from `method_source`.
        actual: String,
    },
    /// Compiling the candidate module added errors: semantic errors, or
    /// error-severity typing findings such as a strict definition's
    /// `typing.unproved-*` errors, which would block running it. Carries
    /// the new error diagnostics that fired between the pre-mutation and
    /// candidate compiles.
    SemanticFailed {
        /// New diagnostics introduced by the candidate compile.
        diagnostics: Vec<Diagnostic>,
    },
    /// The candidate method's specializer vector exactly matches an existing
    /// method on the same generic. The lower runtime layer would silently
    /// accept this and produce ambiguous dispatch; the affordance rejects it
    /// instead. Lower-layer ambiguity remains structurally reachable via
    /// direct [`interloko_runtime::RuntimeLayout::add_method`].
    DuplicateSpecializer {
        /// Existing method whose specializers the candidate duplicates.
        existing_method: sem::MethodId,
        /// Specializer vector shared by both methods.
        specializers: Vec<sem::MethodSpecializer>,
    },
    /// Runtime layout validation rejected the candidate layout. This is a
    /// safety net: the compiler bridge normally produces validated layouts.
    RuntimeValidationFailed {
        /// Underlying runtime layout error.
        error: RuntimeLayoutError,
    },
    /// The target generic is sealed, so no method can be added to it from
    /// outside its source: either the source declares it `define sealed
    /// generic`, or it is a built-in numeric generic, whose methods on
    /// numbers are sealed (see
    /// [`sem::GenericFunctionOrigin::admits_method`]) and which Loko method
    /// source cannot name yet.
    SealedGeneric {
        /// Target generic id supplied by the caller.
        generic: sem::GenericFunctionId,
    },
    /// The annotation target names no parameter, `let` binding, or result
    /// in the current source.
    UnknownAnnotationTarget {
        /// Target supplied by the caller.
        target: AnnotationTarget,
    },
    /// The type source is not a type annotation, or the edited source did
    /// not read it back as the target's whole annotation.
    InvalidTypeSource {
        /// Type source supplied by the caller.
        type_source: String,
    },
}

/// Successful outcome of [`SessionArtifacts::rewind_to`].
///
/// Rewind is an operation *on* the mutation log, not an entry *in* it. The
/// outcome reports how many entries remain after the truncation and which
/// entries were dropped, so callers can react to the change without reading
/// the log themselves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RewindOutcome {
    /// Number of mutation log entries retained after the rewind. This is
    /// the live log length, *not* the next id to be assigned: mutation ids
    /// are stable session event ids, so dropped ids are permanently retired
    /// and the next `apply_mutation` gets the next never-used id (which is
    /// in general greater than `retained_count` after a partial rewind).
    pub retained_count: usize,
    /// Mutation log entries that were dropped, in their original
    /// application order.
    pub dropped: Vec<AppliedMutation>,
    /// How the post-rewind artifacts were produced. The slice always reports
    /// [`RecomputeStrategy::FullCandidateRebuild`]; cache-reuse wording is
    /// reserved for the follow-up `IncrementalReuse` variant.
    pub recompute_strategy: RecomputeStrategy,
}

/// Structured failure returned by [`SessionArtifacts::rewind_to`].
///
/// On every variant the live session is left in its pre-rewind state with
/// no partial updates visible.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum RewindError {
    /// The target mutation id does not name an entry in the current log.
    /// Either the id was never assigned, or it was assigned and later
    /// dropped by a prior rewind (ids are not reused, so a dropped id
    /// never reappears). Callers can enumerate valid targets through
    /// [`SessionArtifacts::mutations`].
    TargetOutOfRange {
        /// Rejected target id.
        target: u32,
        /// Number of entries in the live log when the call was made.
        /// Useful as a hint, but does not bound valid targets: with stable
        /// session event ids the log can have gaps, so a small
        /// `current_count` does not mean only ids `0..current_count` are
        /// valid.
        current_count: usize,
    },
    /// Runtime layout validation rejected the candidate produced by
    /// rebuilding from the retained log. This is a safety net: a valid
    /// retained log should produce a valid layout, so this variant
    /// signals a compiler-bridge bug rather than an ordinary failure mode.
    RuntimeValidationFailed {
        /// Underlying runtime layout error.
        error: RuntimeLayoutError,
    },
    /// An annotate entry's recorded edit did not fit the source composed
    /// from the entries before it. Like a layout failure, this signals a
    /// bug: the log was recorded against this pristine source.
    CompositionFailed,
}

/// Result of replaying a mutation log against a new base source.
///
/// Replay is *prefix replay*: entries are applied in order and the loop
/// stops at the first failure. `applied` contains the entries that
/// succeeded; `failed` is `Some` iff a later entry would have come next;
/// `artifacts` is the ephemeral session built from the new base plus the
/// successfully replayed prefix. The original session is unchanged.
#[derive(Clone, Debug)]
pub struct ReplayOutcome {
    /// Log entries that applied cleanly against the new base, in order.
    /// Each entry's `mutation_id` is the original id from the source log;
    /// replay never re-allocates ids.
    pub applied: Vec<AppliedMutation>,
    /// First entry that failed to apply, if any. When `None`, the entire
    /// log replayed cleanly.
    pub failed: Option<ReplayFailure>,
    /// Ephemeral session derived from the new base plus the successfully
    /// replayed prefix. Callers may inspect or adopt it; nothing about the
    /// original session has changed.
    pub artifacts: SessionArtifacts,
}

/// First log entry that failed to replay against a new base source.
#[derive(Clone, Debug)]
pub struct ReplayFailure {
    /// Original `mutation_id` of the failing entry.
    pub mutation_id: u32,
    /// Position of the failing entry in the original log.
    pub log_index: usize,
    /// Original [`SessionMutation`] request that failed to apply.
    pub request: SessionMutation,
    /// Structured cause from the apply path, reusing the same error
    /// taxonomy that [`SessionArtifacts::apply_mutation`] uses.
    pub cause: MutationError,
}

/// Kind of top-level source form reported by a session artifact.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TopLevelFormKind {
    /// `define class`.
    Class,
    /// `define generic`.
    Generic,
    /// `define method`.
    Method,
    /// `define function`.
    Function,
    /// `define constant`.
    Constant,
}

/// Source span for one parser-recognized top-level form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TopLevelFormSpan {
    /// Zero-based index among parser-recognized top-level forms.
    pub index: usize,
    /// Form kind.
    pub kind: TopLevelFormKind,
    /// Byte span of the parsed form, excluding leading/trailing trivia.
    pub span: Span,
}

/// Origin of a compiler-recognized source form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceFormOrigin {
    /// Form came from the base Loko CST.
    BaseCst,
    /// Form was emitted by a staged grammar region.
    StagedGrammar {
        /// Staged region slug.
        region: String,
        /// Zero-based form index inside the staged region.
        form_index: usize,
    },
}

/// Kind of compiler-recognized source form.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SourceFormKind {
    /// Base `define class`.
    Class,
    /// Base `define generic`.
    Generic,
    /// Base `define method`.
    Method,
    /// Base `define function`.
    Function,
    /// Base `define constant`.
    Constant,
    /// Staged frontend class form.
    FrontendClass,
    /// Staged frontend function form.
    FrontendFunction,
}

impl SourceFormKind {
    /// Returns a stable display label for this form kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Class => "class definition",
            Self::Generic => "generic definition",
            Self::Method => "method definition",
            Self::Function => "function definition",
            Self::Constant => "constant definition",
            Self::FrontendClass => "frontend class",
            Self::FrontendFunction => "frontend function",
        }
    }
}

/// Unified provenance record for one source-level form.
///
/// Base Loko definitions and staged grammar emissions both appear here so
/// tools can ask "what source forms did this compile see?" without knowing
/// which frontend path produced each form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceFormProvenance {
    /// Stable display id within this compile.
    pub id: String,
    /// Form kind.
    pub kind: SourceFormKind,
    /// Human-readable title.
    pub title: String,
    /// Original source span.
    pub span: Span,
    /// Origin path that produced the form.
    pub origin: SourceFormOrigin,
    /// Grammar activation that parsed or emitted the form.
    pub activation: Option<grammar_frontend::GrammarActivationId>,
    /// Grammar that parsed or emitted the form.
    pub grammar: Option<grammar_frontend::GrammarId>,
    /// Environment-object ids produced from this form when known.
    pub produced_object_ids: Vec<String>,
    /// Leading documentation comment lines attached to this form.
    ///
    /// Lines come from the contiguous `///` block immediately before the
    /// source form, with the marker and one optional following space removed.
    pub doc_comments: Vec<String>,
    /// Grammar rule applications associated with this form.
    pub rule_applications: Vec<GrammarRuleApplication>,
    /// Staged frontend form payload, when this came from a staged grammar.
    pub frontend_form: Option<FrontendForm>,
}

/// Owned summary of one CST node that intersects a tooling query.
///
/// Returned by [`SessionArtifacts::syntax_nodes_containing_span`] so editor,
/// report, and REPL callers can reason about CST shape without borrowing the
/// full syntax tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyntaxNodeSummary {
    /// Stable-ish CST node identity.
    pub id: SyntaxNodeId,
    /// CST node kind.
    pub kind: CstKind,
    /// Source span covered by this node.
    pub span: Span,
    /// Depth from the CST root, where the root is depth zero.
    pub depth: usize,
}

/// Owned summary of one token that intersects a tooling query.
///
/// Returned by [`SessionArtifacts::syntax_tokens_intersecting_span`] and
/// [`SessionArtifacts::syntax_trivia_intersecting_span`]. The token text is
/// copied out of the source so callers can display the summary without keeping
/// a borrow into [`SessionArtifacts`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyntaxTokenSummary {
    /// Token kind.
    pub kind: TokenKind,
    /// Source span covered by this token.
    pub span: Span,
    /// Token text copied from the source.
    pub text: String,
}

/// Owned parse/provenance view for one source span.
///
/// Returned by [`SessionArtifacts::parse_view_for_span`] so editor, REPL, and
/// report callers can show the CST path, tokens, grammar applications, and
/// parser diagnostics for the same source selection without duplicating
/// traversal logic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceParseView {
    /// Queried source span.
    pub span: Span,
    /// CST nodes containing the queried span, outermost to innermost.
    pub nodes: Vec<SyntaxNodeSummary>,
    /// Non-trivia tokens intersecting the queried span.
    pub tokens: Vec<SyntaxTokenSummary>,
    /// Trivia tokens intersecting the queried span.
    pub trivia: Vec<SyntaxTokenSummary>,
    /// Grammar rule applications that touch the queried span, smallest first.
    pub rule_applications: Vec<GrammarRuleApplication>,
    /// Grammar diagnostic facts that touch the queried span.
    pub diagnostics: Vec<GrammarDiagnosticFact>,
}

/// Composes session source from the pristine base and applied log entries,
/// in order: an add-method entry appends its method source, and an annotate
/// entry applies the edit it recorded, whose span is in the coordinates of
/// the source composed so far. The helper is the source-side seed for
/// log-driven rebuilds; the apply path and rewind both use it.
///
/// Returns `None` when an annotate entry's edit does not fit, which means
/// the entries were not applied to this base.
pub(super) fn compose_source_from_log(
    pristine: &str,
    entries: &[AppliedMutation],
) -> Option<String> {
    let mut composed = String::from(pristine);
    for entry in entries {
        match (&entry.request, &entry.outcome.effect) {
            (SessionMutation::AddMethod { method_source, .. }, _) => {
                append_method_source(&mut composed, method_source);
            }
            (SessionMutation::Annotate { .. }, MutationEffect::Annotated(outcome)) => {
                composed = outcome.edit.apply(&composed)?;
            }
            (SessionMutation::Annotate { .. }, MutationEffect::InsertedMethod(_)) => return None,
        }
    }
    Some(composed)
}

/// Appends a method's source the way add-method composes it: a blank line
/// between definitions plus a trailing newline.
pub(super) fn append_method_source(composed: &mut String, method_source: &str) {
    composed.push_str("\n\n");
    composed.push_str(method_source.trim());
    composed.push('\n');
}

/// The candidate's error diagnostics beyond those in `previous` (counted by
/// code): what a mutation introduced. Advisory warnings never reject a
/// mutation.
pub(super) fn new_error_diagnostics(
    previous: &[DiagnosticCode],
    candidate: &SessionArtifacts,
) -> Vec<Diagnostic> {
    candidate
        .diagnostics
        .iter()
        .filter(|diag| diag.is_error())
        .filter(|diag| {
            let code = diag.code;
            let pre_count = previous.iter().filter(|c| **c == code).count();
            let after_count = candidate
                .diagnostics
                .iter()
                .filter(|d| d.is_error() && d.code == code)
                .count();
            after_count > pre_count
        })
        .cloned()
        .collect()
}

pub(super) fn collect_top_level_forms(tree: &SyntaxTree) -> Vec<TopLevelFormSpan> {
    tree.root
        .children
        .iter()
        .filter_map(|child| match child {
            CstElement::Node(node) => top_level_form_kind(node.kind).map(|kind| (kind, node)),
            CstElement::Token(_) => None,
        })
        .enumerate()
        .map(|(index, (kind, node))| TopLevelFormSpan {
            index,
            kind,
            span: node.span,
        })
        .collect()
}

pub(super) fn top_level_form_kind(kind: crate::syntax::CstKind) -> Option<TopLevelFormKind> {
    match kind {
        crate::syntax::CstKind::Class => Some(TopLevelFormKind::Class),
        crate::syntax::CstKind::Generic => Some(TopLevelFormKind::Generic),
        crate::syntax::CstKind::Method => Some(TopLevelFormKind::Method),
        crate::syntax::CstKind::Function => Some(TopLevelFormKind::Function),
        crate::syntax::CstKind::Constant => Some(TopLevelFormKind::Constant),
        _ => None,
    }
}

pub(super) fn collect_source_forms(artifacts: &SessionArtifacts) -> Vec<SourceFormProvenance> {
    let objects = artifacts.environment_objects();
    let mut forms = collect_base_source_forms(artifacts, &objects);
    forms.extend(collect_staged_source_forms(artifacts, &objects));
    forms.sort_by_key(|form| {
        (
            form.span.start,
            form.span.end,
            source_form_origin_order(&form.origin),
            form.id.clone(),
        )
    });
    forms
}

pub(super) fn collect_base_source_forms(
    artifacts: &SessionArtifacts,
    objects: &[EnvironmentObject],
) -> Vec<SourceFormProvenance> {
    artifacts
        .top_level_forms()
        .into_iter()
        .map(|form| SourceFormProvenance {
            id: format!("form:f{}", form.index),
            kind: source_form_kind_from_top_level(form.kind),
            title: source_form_kind_from_top_level(form.kind)
                .as_str()
                .to_string(),
            span: form.span,
            origin: SourceFormOrigin::BaseCst,
            activation: activation_for_span(&artifacts.grammar_parse, form.span)
                .map(|activation| activation.id),
            grammar: activation_for_span(&artifacts.grammar_parse, form.span)
                .map(|activation| activation.grammar),
            produced_object_ids: produced_object_ids_for_span(objects, form.span),
            doc_comments: leading_doc_comments_for_span(&artifacts.syntax, form.span),
            rule_applications: grammar_rule_applications_touching_span(
                &artifacts.grammar_parse,
                form.span,
            ),
            frontend_form: None,
        })
        .collect()
}

pub(super) fn collect_staged_source_forms(
    artifacts: &SessionArtifacts,
    objects: &[EnvironmentObject],
) -> Vec<SourceFormProvenance> {
    let mut forms = Vec::new();
    for region in &artifacts.grammar_parse.staged_regions {
        for (index, form) in region.forms.iter().enumerate() {
            forms.push(SourceFormProvenance {
                id: format!("staged-form:{}/f{}", region.object_slug, index),
                kind: source_form_kind_from_frontend(form),
                title: source_form_title_from_frontend(form),
                span: form.source_span,
                origin: SourceFormOrigin::StagedGrammar {
                    region: region.object_slug.clone(),
                    form_index: index,
                },
                activation: Some(region.activation),
                grammar: Some(region.grammar),
                produced_object_ids: produced_object_ids_for_span(objects, form.source_span),
                doc_comments: Vec::new(),
                rule_applications: grammar_rule_applications_touching_list(
                    &region.rule_applications,
                    form.source_span,
                ),
                frontend_form: Some(form.clone()),
            });
        }
    }
    forms
}

pub(super) fn source_form_kind_from_top_level(kind: TopLevelFormKind) -> SourceFormKind {
    match kind {
        TopLevelFormKind::Class => SourceFormKind::Class,
        TopLevelFormKind::Generic => SourceFormKind::Generic,
        TopLevelFormKind::Method => SourceFormKind::Method,
        TopLevelFormKind::Function => SourceFormKind::Function,
        TopLevelFormKind::Constant => SourceFormKind::Constant,
    }
}

pub(super) fn source_form_kind_from_frontend(form: &FrontendForm) -> SourceFormKind {
    match form.kind {
        FrontendFormKind::Class(_) => SourceFormKind::FrontendClass,
        FrontendFormKind::Function(_) => SourceFormKind::FrontendFunction,
    }
}

pub(super) fn source_form_title_from_frontend(form: &FrontendForm) -> String {
    match &form.kind {
        FrontendFormKind::Class(class) => format!("frontend class {}", class.name),
        FrontendFormKind::Function(function) => format!("frontend function {}", function.name),
    }
}

pub(super) fn leading_doc_comments_for_span(tree: &SyntaxTree, span: Span) -> Vec<String> {
    let mut index = tree
        .tokens
        .partition_point(|token| token.span.start < span.start);
    let mut docs = Vec::new();
    let mut saw_doc = false;

    while index > 0 {
        index -= 1;
        let token = tree.tokens[index];
        let text = token.text(&tree.source);
        match token.kind {
            TokenKind::DocComment => {
                if !is_line_leading_comment(&tree.source, token.span.start) {
                    break;
                }
                saw_doc = true;
                docs.push(normalize_doc_comment_text(text));
            }
            TokenKind::Whitespace => {
                if whitespace_has_blank_line(text) {
                    break;
                }
            }
            TokenKind::Comment => break,
            kind if kind.is_trivia() => {
                if saw_doc {
                    break;
                }
            }
            _ => break,
        }
    }

    docs.reverse();
    docs
}

pub(super) fn normalize_doc_comment_text(text: &str) -> String {
    let text = text.strip_suffix('\r').unwrap_or(text);
    let without_marker = text.strip_prefix("///").unwrap_or(text);
    without_marker
        .strip_prefix(' ')
        .unwrap_or(without_marker)
        .to_string()
}

pub(super) fn whitespace_has_blank_line(text: &str) -> bool {
    text.bytes().filter(|byte| *byte == b'\n').count() >= 2
}

pub(super) fn is_line_leading_comment(source: &str, start: usize) -> bool {
    let line_start = source[..start].rfind('\n').map_or(0, |index| index + 1);
    source[line_start..start].chars().all(char::is_whitespace)
}

pub(super) fn source_form_origin_order(origin: &SourceFormOrigin) -> usize {
    match origin {
        SourceFormOrigin::BaseCst => 0,
        SourceFormOrigin::StagedGrammar { .. } => 1,
    }
}

pub(super) fn activation_for_span(
    report: &GrammarParseReport,
    span: Span,
) -> Option<&GrammarActivation> {
    report
        .activations
        .iter()
        .filter(|activation| span_contains(activation.span, span))
        .min_by_key(|activation| {
            (
                activation.span.end.saturating_sub(activation.span.start),
                activation.span.start,
            )
        })
}

pub(super) fn produced_object_ids_for_span(
    objects: &[EnvironmentObject],
    span: Span,
) -> Vec<String> {
    let mut ids = objects
        .iter()
        .filter(|object| {
            object.origin == EnvironmentOrigin::SourceAuthored
                && object
                    .source
                    .span
                    .is_some_and(|object_span| span_contains(span, object_span))
        })
        .map(|object| object.id.to_string())
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

pub(super) fn collect_syntax_nodes_containing_span(
    node: &CstNode,
    span: Span,
    depth: usize,
    out: &mut Vec<SyntaxNodeSummary>,
) {
    if !span_contains(node.span, span) {
        return;
    }
    out.push(SyntaxNodeSummary {
        id: node.id,
        kind: node.kind,
        span: node.span,
        depth,
    });
    for child in &node.children {
        if let CstElement::Node(child) = child {
            collect_syntax_nodes_containing_span(child, span, depth + 1, out);
        }
    }
}

pub(super) fn span_contains(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

pub(super) fn span_intersects_query(item: Span, query: Span) -> bool {
    if query.is_empty() {
        item.start <= query.start && query.start < item.end
    } else {
        item.start < query.end && query.start < item.end
    }
}

pub(super) fn span_touches_query(item: Span, query: Span) -> bool {
    if query.is_empty() {
        item.start <= query.start && query.start <= item.end
    } else if item.is_empty() {
        query.start <= item.start && item.start <= query.end
    } else {
        item.start < query.end && query.start < item.end
    }
}

pub(super) fn grammar_rule_applications_touching_span(
    report: &GrammarParseReport,
    span: Span,
) -> Vec<GrammarRuleApplication> {
    grammar_rule_applications_touching_list(&report.provenance.applications, span)
}

pub(super) fn grammar_rule_applications_touching_list(
    source: &[GrammarRuleApplication],
    span: Span,
) -> Vec<GrammarRuleApplication> {
    let mut applications = source
        .iter()
        .filter(|application| span_touches_query(application.span, span))
        .cloned()
        .collect::<Vec<_>>();
    applications.sort_by_key(|application| {
        (
            application.span.end.saturating_sub(application.span.start),
            application.span.start,
        )
    });
    applications
}

impl SessionArtifacts {
    /// Returns parser-recognized top-level source forms in source order.
    ///
    /// These spans come from the compiler's CST, so tools can anchor their
    /// source-buffer views to parser facts rather than rescanning source text.
    #[must_use]
    pub fn top_level_forms(&self) -> Vec<TopLevelFormSpan> {
        collect_top_level_forms(&self.syntax)
    }

    /// Returns all source forms recognized by this compile.
    ///
    /// Unlike [`SessionArtifacts::top_level_forms`], this includes both base
    /// Loko CST definitions and structural frontend forms emitted by staged
    /// grammars. This is the preferred API for reports, workbenches, and source
    /// inspectors that need to explain the user-facing units of source.
    #[must_use]
    pub fn source_forms(&self) -> Vec<SourceFormProvenance> {
        collect_source_forms(self)
    }

    /// Returns CST nodes that contain `span`, ordered outermost to innermost.
    ///
    /// A zero-width `span` acts like a cursor position. Results are owned
    /// summaries rather than borrowed [`CstNode`] values so tooling can keep
    /// them after releasing the artifact borrow.
    #[must_use]
    pub fn syntax_nodes_containing_span(&self, span: Span) -> Vec<SyntaxNodeSummary> {
        let mut nodes = Vec::new();
        collect_syntax_nodes_containing_span(&self.syntax.root, span, 0, &mut nodes);
        nodes
    }

    /// Returns non-trivia tokens that intersect `span`, in source order.
    ///
    /// A zero-width `span` acts like a cursor position and returns the token
    /// under the cursor when one exists.
    #[must_use]
    pub fn syntax_tokens_intersecting_span(&self, span: Span) -> Vec<SyntaxTokenSummary> {
        self.syntax
            .tokens
            .iter()
            .copied()
            .filter(|token| !token.kind.is_trivia())
            .filter(|token| span_intersects_query(token.span, span))
            .map(|token| SyntaxTokenSummary {
                kind: token.kind,
                span: token.span,
                text: token.text(&self.syntax.source).to_string(),
            })
            .collect()
    }

    /// Returns trivia tokens that intersect `span`, in source order.
    ///
    /// A zero-width `span` acts like a cursor position and returns the trivia
    /// token under the cursor when one exists. Comments stay out of the CST but
    /// remain available through this query for formatters, documentation
    /// tooling, and source-preserving edits.
    #[must_use]
    pub fn syntax_trivia_intersecting_span(&self, span: Span) -> Vec<SyntaxTokenSummary> {
        self.syntax
            .tokens
            .iter()
            .copied()
            .filter(|token| token.kind.is_trivia())
            .filter(|token| span_intersects_query(token.span, span))
            .map(|token| SyntaxTokenSummary {
                kind: token.kind,
                span: token.span,
                text: token.text(&self.syntax.source).to_string(),
            })
            .collect()
    }

    /// Returns grammar diagnostic facts that touch `span`.
    ///
    /// This is a tooling query: non-empty spans overlap normally, while
    /// zero-width spans are treated as cursor positions.
    #[must_use]
    pub fn grammar_diagnostics_intersecting_span(&self, span: Span) -> Vec<GrammarDiagnosticFact> {
        self.grammar_parse
            .grammar_diagnostics
            .iter()
            .filter(|fact| span_touches_query(fact.span, span))
            .cloned()
            .collect()
    }

    /// Returns recorded grammar-rule applications that contain `span`.
    ///
    /// This uses the parser provenance recorded in
    /// [`GrammarParseReport::provenance`], not a form-kind heuristic. Results
    /// are ordered from the smallest containing span to the largest so cursor
    /// tooling sees the most specific rule first.
    #[must_use]
    pub fn grammar_rule_applications_containing_span(
        &self,
        span: Span,
    ) -> Vec<GrammarRuleApplication> {
        let mut applications = self
            .grammar_parse
            .provenance
            .applications
            .iter()
            .filter(|application| span_contains(application.span, span))
            .cloned()
            .collect::<Vec<_>>();
        applications.sort_by_key(|application| {
            (
                application.span.end.saturating_sub(application.span.start),
                application.span.start,
            )
        });
        applications
    }

    /// Returns the parse/provenance view for one source span.
    ///
    /// This is the preferred tooling entry point for source selections. It
    /// joins CST containment, token intersection, parser rule applications, and
    /// parser diagnostics into one owned value that downstream tools can render
    /// without keeping internal tree borrows alive.
    #[must_use]
    pub fn parse_view_for_span(&self, span: Span) -> SourceParseView {
        SourceParseView {
            span,
            nodes: self.syntax_nodes_containing_span(span),
            tokens: self.syntax_tokens_intersecting_span(span),
            trivia: self.syntax_trivia_intersecting_span(span),
            rule_applications: grammar_rule_applications_touching_span(&self.grammar_parse, span),
            diagnostics: self.grammar_diagnostics_intersecting_span(span),
        }
    }

    /// Returns the live EOP mutation log in application order.
    ///
    /// Each entry represents one successful
    /// [`SessionArtifacts::apply_mutation`] call. The log is the single
    /// source of truth for session-mutation provenance; the `sequence`
    /// carried by a method's [`sem::MethodOrigin::Session`] matches the
    /// `mutation_id` of the log entry that inserted it.
    #[must_use]
    pub fn mutations(&self) -> &[AppliedMutation] {
        &self.mutations
    }

    /// Returns the pristine source text fixed at first compile and
    /// preserved byte-for-byte across every mutation rebuild. This is
    /// the rebuild base used by `apply_mutation`, `rewind_to`, and
    /// `replay_against`; durable transcripts persist it as `base.loko`.
    #[must_use]
    pub fn pristine_source(&self) -> &str {
        &self.pristine_source
    }

    /// Overrides the next mutation id counter.
    ///
    /// Used by transcript restore to set the ephemeral session's
    /// counter to the originating session's recorded high-water mark,
    /// rather than the `max(applied) + 1` value the replay loop would
    /// otherwise leave behind. Crate-private because the only honest
    /// caller is the restore path; an outside caller setting an
    /// arbitrary counter could silently allow id reuse. Gated on the
    /// `std` feature because the transcript module that uses it is
    /// itself `std`-gated, and a default/no-std build would otherwise
    /// see this as dead code.
    #[cfg(feature = "std")]
    pub(crate) fn set_next_mutation_id(&mut self, value: u32) {
        self.next_mutation_id = value;
    }

    /// Applies one structured EOP mutation through candidate-and-swap.
    ///
    /// On success the live session is replaced with a fully recomputed set of
    /// artifacts and a structured [`MutationOutcome`] is returned. On any
    /// failure the live session is left unchanged and the structured
    /// [`MutationError`] explains the rejection.
    ///
    /// This slice runs the full pipeline on every mutation; narrowing through
    /// the artifact graph is intentionally a follow-up commit.
    pub fn apply_mutation(
        &mut self,
        mutation: SessionMutation,
    ) -> Result<MutationOutcome, MutationError> {
        let mutation_id = self.next_mutation_id;
        self.apply_session_mutation_with_id(mutation, mutation_id)
    }

    /// Applies one structured EOP mutation through candidate-and-swap with
    /// an explicit mutation id.
    ///
    /// This is the internal entry point used by [`Self::apply_mutation`]
    /// (which supplies `self.next_mutation_id`), [`Self::replay_against`]
    /// (which supplies each replayed entry's original id), and the
    /// transcript restore path (which supplies each persisted event's
    /// recorded id). Replay must preserve original ids so the ephemeral
    /// session's [`sem::MethodOrigin::Session`] markers match the log it
    /// was derived from; allocating fresh ids during replay would
    /// silently break that correspondence.
    pub(crate) fn apply_session_mutation_with_id(
        &mut self,
        mutation: SessionMutation,
        mutation_id: u32,
    ) -> Result<MutationOutcome, MutationError> {
        let outcome = match &mutation {
            SessionMutation::AddMethod {
                generic,
                method_source,
            } => self.apply_add_method(*generic, method_source, mutation_id)?,
            SessionMutation::Annotate {
                target,
                type_source,
            } => self.apply_annotate(target, type_source, mutation_id)?,
        };
        // The mutation log is the single source of truth for provenance.
        // The apply step already swapped in the candidate with the prior
        // log copied forward; this push records the new entry on top so
        // SessionArtifacts::mutations() reflects the application order.
        self.mutations.push(AppliedMutation {
            mutation_id: outcome.mutation_id,
            request: mutation,
            outcome: outcome.clone(),
        });
        Ok(outcome)
    }

    pub(super) fn apply_add_method(
        &mut self,
        generic: sem::GenericFunctionId,
        method_source: &str,
        mutation_id: u32,
    ) -> Result<MutationOutcome, MutationError> {
        let target_generic = self
            .sem
            .generics
            .get(generic.0 as usize)
            .ok_or(MutationError::UnknownGeneric { generic })?
            .clone();
        // A session mutation comes from outside the source, which a sealed
        // generic's methods are confined to.
        if matches!(
            target_generic.origin,
            sem::GenericFunctionOrigin::Numeric { .. }
        ) || target_generic.sealing.is_sealed()
        {
            return Err(MutationError::SealedGeneric { generic });
        }

        let original_class_count = self.ast.classes.len();
        let original_generic_count = self.ast.generics.len();
        let original_function_count = self.ast.functions.len();
        let original_user_method_count = self.ast.methods.len();
        // Advisory warnings never reject a mutation; only errors count.
        let pre_mutation_diagnostic_codes: Vec<DiagnosticCode> = self
            .diagnostics
            .iter()
            .filter(|diag| diag.is_error())
            .map(|diag| diag.code)
            .collect();

        // Compose the candidate source deterministically from the pristine
        // source plus the existing log plus the pending request. This keeps
        // `self.source.source` from growing in place: pristine is the
        // rebuild base; the composed text is recomputed every time.
        let mut candidate_source_text =
            compose_source_from_log(&self.pristine_source, &self.mutations)
                .ok_or(MutationError::NotAMethodDefinition)?;
        append_method_source(&mut candidate_source_text, method_source);
        let mut candidate_source_file = self.source.clone();
        candidate_source_file.source = candidate_source_text;

        let candidate = compile_file_with_registries(
            &candidate_source_file,
            RuntimeMode::CompileOnly,
            self.grammar_registry,
            &self.host_registry,
            self.typing.config,
            self.codegen_policy,
            self.run_limits,
        );

        let new_diagnostics = new_error_diagnostics(&pre_mutation_diagnostic_codes, &candidate);

        // Parse failures must be reported before structural delta checks,
        // because a malformed mutation source may not produce a new AST method
        // at all.
        let parse_failures: Vec<Diagnostic> = new_diagnostics
            .iter()
            .filter(|d| is_syntax_failure(d.code))
            .cloned()
            .collect();
        if !parse_failures.is_empty() {
            return Err(MutationError::ParseFailed {
                diagnostics: parse_failures,
            });
        }

        // After parse success, the only allowed shape change is exactly one
        // new method appended. This rejects class/generic/function additions
        // that share the mutation source, which are out of scope for this
        // slice.
        if candidate.ast.classes.len() != original_class_count
            || candidate.ast.generics.len() != original_generic_count
            || candidate.ast.functions.len() != original_function_count
            || candidate.ast.methods.len() != original_user_method_count + 1
        {
            return Err(MutationError::NotAMethodDefinition);
        }

        // sem::lower_module lowers AST methods in source order before
        // appending compiler-synthesized slot setters, so a candidate that
        // appended exactly one AST method places the inserted method at sem
        // index original_user_method_count.
        let new_method_index = original_user_method_count;
        let new_method = candidate
            .sem
            .methods
            .get(new_method_index)
            .ok_or(MutationError::NotAMethodDefinition)?
            .clone();

        if new_method.generic != generic {
            let actual_name = candidate
                .sem
                .generics
                .get(new_method.generic.0 as usize)
                .map_or_else(|| String::from("<unresolved>"), |g| g.name.clone());
            return Err(MutationError::GenericNameMismatch {
                generic,
                expected: target_generic.name,
                actual: actual_name,
            });
        }

        // Duplicate-specializer check runs before the general semantic-error
        // check because an exact specializer match also fires sem's ambiguity
        // diagnostic; the session-level affordance reports this specific
        // failure mode rather than the broader semantic-failed bucket.
        for (other_index, other) in candidate.sem.methods.iter().enumerate() {
            if other_index == new_method_index {
                continue;
            }
            if other.generic == new_method.generic && other.specializers == new_method.specializers
            {
                return Err(MutationError::DuplicateSpecializer {
                    existing_method: other.id,
                    specializers: other.specializers.clone(),
                });
            }
        }

        // Anything else new in the diagnostic set is a genuine semantic
        // failure (unknown class, type mismatch, etc.).
        let semantic_failures: Vec<Diagnostic> = new_diagnostics
            .into_iter()
            .filter(|d| {
                !matches!(
                    d.code,
                    DiagnosticCode::SyntaxExpectedExpression
                        | DiagnosticCode::SyntaxExpectedToken
                        | DiagnosticCode::AmbiguousGenericMethodDispatch
                )
            })
            .collect();
        if !semantic_failures.is_empty() {
            return Err(MutationError::SemanticFailed {
                diagnostics: semantic_failures,
            });
        }

        let runtime_layout = runtime_bridge::runtime_layout_from_sem(&candidate.sem);
        if let Err(error) = runtime_layout.validate() {
            return Err(MutationError::RuntimeValidationFailed { error });
        }

        // Mutation ids are stable session event ids supplied by the caller
        // (apply_mutation uses self.next_mutation_id; replay uses each
        // entry's original id). The next-id counter advances to one past
        // whichever id is larger, so a normal apply increments by one and
        // a replay that uses out-of-order historical ids still leaves the
        // counter strictly above the max ever assigned.
        let new_method_definition = new_method.definition;

        // Affected list is the dependency-graph truth, not "what we just
        // recomputed". The front of the pipeline re-runs because the source
        // was appended to. From the inserted method on, the graph decides:
        // its own lookup, lowering, and tape; its generic's dispatcher and
        // method table; and, because the table changed, the typing of every
        // definition that sends to the generic. Contracts the method leaves
        // unchanged stop the drain, so unrelated methods' artifacts are
        // absent.
        //
        // EnvironmentResolution and GrammarStack are derived from the source
        // file's grammar environment, which is unchanged by an add-method
        // mutation, so they are not affected.
        let affected_artifacts = self.affected_by(&candidate, new_method_definition);
        self.swap_in_candidate(candidate, mutation_id);
        // Tag the freshly inserted method. apply_mutation will push the
        // matching AppliedMutation onto the log after the swap.
        self.sem.methods[new_method.id.0 as usize].origin = sem::MethodOrigin::Session {
            sequence: mutation_id,
        };

        Ok(MutationOutcome {
            mutation_id,
            effect: MutationEffect::InsertedMethod(new_method.id),
            affected_artifacts,
            recompute_strategy: RecomputeStrategy::FullCandidateRebuild,
        })
    }

    /// The artifacts a candidate changed, starting from `definition`'s
    /// semantic IR.
    ///
    /// The list is the dependency-graph truth, not "what we just
    /// recomputed". The front of the pipeline re-runs because the source
    /// changed. From the definition on, the graph decides, and contracts and
    /// method tables the change leaves unchanged stop the drain, so unrelated
    /// definitions' artifacts are absent.
    ///
    /// EnvironmentResolution and GrammarStack are derived from the source
    /// file's grammar environment, which no mutation changes, so they are not
    /// affected.
    pub(super) fn affected_by(
        &self,
        candidate: &Self,
        definition: DefinitionId,
    ) -> Vec<QueryArtifact> {
        let mut affected_artifacts = Vec::from([
            QueryArtifact::Source,
            QueryArtifact::GrammarParse,
            QueryArtifact::Parse,
            QueryArtifact::Ast,
            QueryArtifact::Bind,
        ]);
        let drained = candidate.invalidation.clone().changed_with_cutoff(
            &[QueryArtifact::DefinitionSem(definition)],
            |artifact| {
                artifact_fingerprint(artifact, self) == artifact_fingerprint(artifact, candidate)
            },
        );
        for artifact in drained {
            if !affected_artifacts.contains(&artifact) {
                affected_artifacts.push(artifact);
            }
        }
        affected_artifacts
    }

    /// Replaces the live session with an accepted candidate, carrying the
    /// session's history forward.
    pub(super) fn swap_in_candidate(&mut self, mut candidate: Self, mutation_id: u32) {
        // Carry the mutation log forward onto the candidate so the new
        // entry can be appended (in apply_session_mutation_with_id) after
        // the swap.
        candidate.mutations = core::mem::take(&mut self.mutations);
        // Preserve the pristine source across the rebuild. The candidate's
        // pristine_source was initialized to the composed candidate text;
        // the live session's pristine_source is the rebuild base and must
        // not drift.
        candidate.pristine_source = core::mem::take(&mut self.pristine_source);
        // Advance the stable id counter. apply_session_mutation_with_id
        // appends the new AppliedMutation entry after the swap; the counter
        // on the candidate already accounts for it. max() against
        // self.next_mutation_id ensures replay's out-of-order ids do not
        // accidentally roll the counter backward.
        candidate.next_mutation_id = self.next_mutation_id.max(mutation_id.saturating_add(1));
        candidate.retag_session_methods();
        *self = candidate;
    }

    /// Restores [`sem::MethodOrigin::Session`] on every method the log
    /// inserted.
    ///
    /// A rebuild parses prior session-inserted methods out of the composed
    /// source as ordinary source-origin definitions, which clears their
    /// marker. Each add-method entry's inserted method still points at the
    /// same method id in the recompiled sem module (slot setters move; user
    /// methods do not), so provenance is derived from the log, not from
    /// method-count arithmetic.
    pub(super) fn retag_session_methods(&mut self) {
        for entry in &self.mutations {
            if let Some(method) = entry.outcome.inserted_method() {
                self.sem.methods[method.0 as usize].origin = sem::MethodOrigin::Session {
                    sequence: entry.mutation_id,
                };
            }
        }
    }

    pub(super) fn apply_annotate(
        &mut self,
        target: &AnnotationTarget,
        type_source: &str,
        mutation_id: u32,
    ) -> Result<MutationOutcome, MutationError> {
        let (candidate, outcome) = self.annotation_candidate(target, type_source)?;
        let affected_artifacts = self.affected_by(&candidate, outcome.annotated.definition());
        self.swap_in_candidate(candidate, mutation_id);
        Ok(MutationOutcome {
            mutation_id,
            effect: MutationEffect::Annotated(alloc::boxed::Box::new(outcome)),
            affected_artifacts,
            recompute_strategy: RecomputeStrategy::FullCandidateRebuild,
        })
    }

    /// Reports what annotating `target` with `type_source` would change,
    /// without applying it.
    ///
    /// This runs the same candidate compile and checks as
    /// [`SessionMutation::Annotate`], so it fails exactly when applying
    /// would, and its [`AnnotationOutcome::delta`] is what applying would
    /// report. The session, its log, and its id counter are unchanged.
    ///
    /// # Errors
    ///
    /// Returns the [`MutationError`] applying would return.
    pub fn preview_annotation(
        &self,
        target: &AnnotationTarget,
        type_source: &str,
    ) -> Result<AnnotationOutcome, MutationError> {
        self.annotation_candidate(target, type_source)
            .map(|(_, outcome)| outcome)
    }

    /// Builds and checks the candidate an annotation would produce.
    pub(super) fn annotation_candidate(
        &self,
        target: &AnnotationTarget,
        type_source: &str,
    ) -> Result<(Self, AnnotationOutcome), MutationError> {
        let type_source = type_source.trim();
        let invalid = || MutationError::InvalidTypeSource {
            type_source: type_source.to_string(),
        };
        let unknown = || MutationError::UnknownAnnotationTarget {
            target: target.clone(),
        };
        if !annotation::is_type_source(type_source) {
            return Err(invalid());
        }
        let site = self
            .annotation_sites()
            .into_iter()
            .find(|site| &site.target == target)
            .ok_or_else(unknown)?;
        let edit = site.edit(type_source).ok_or_else(unknown)?;
        let mut candidate_source_file = self.source.clone();
        candidate_source_file.source = edit.apply(&self.source.source).ok_or_else(unknown)?;
        let candidate = compile_file_with_registries(
            &candidate_source_file,
            RuntimeMode::CompileOnly,
            self.grammar_registry,
            &self.host_registry,
            self.typing.config,
            self.codegen_policy,
            self.run_limits,
        );

        let pre_mutation_diagnostic_codes: Vec<DiagnosticCode> = self
            .diagnostics
            .iter()
            .filter(|diag| diag.is_error())
            .map(|diag| diag.code)
            .collect();
        let new_diagnostics = new_error_diagnostics(&pre_mutation_diagnostic_codes, &candidate);
        let (parse_failures, semantic_failures): (Vec<Diagnostic>, Vec<Diagnostic>) =
            new_diagnostics
                .into_iter()
                .partition(|diag| is_syntax_failure(diag.code));
        if !parse_failures.is_empty() {
            return Err(MutationError::ParseFailed {
                diagnostics: parse_failures,
            });
        }
        if !semantic_failures.is_empty() {
            return Err(MutationError::SemanticFailed {
                diagnostics: semantic_failures,
            });
        }

        // The edit may change only the one annotation: the same definitions,
        // in the same order, with the target now carrying exactly the
        // requested type. A method's definition id follows its specializers,
        // so definitions are paired by position.
        let definitions = paired_definitions(&self.ast, &candidate.ast).ok_or_else(invalid)?;
        let remap = |definition: DefinitionId| {
            definitions
                .iter()
                .find(|(old, _)| *old == definition)
                .map_or(definition, |(_, new)| *new)
        };
        let annotated = target.in_definition(remap(target.definition()));
        let written = candidate
            .annotation_sites()
            .into_iter()
            .find(|site| site.target == annotated)
            .and_then(|site| site.written);
        if !written.is_some_and(|(text, _)| annotation::same_type_source(&text, type_source)) {
            return Err(invalid());
        }

        let runtime_layout = runtime_bridge::runtime_layout_from_sem(&candidate.sem);
        if let Err(error) = runtime_layout.validate() {
            return Err(MutationError::RuntimeValidationFailed { error });
        }

        let mut edited = alloc::vec![target.definition()];
        if annotated.definition() != target.definition() {
            edited.push(annotated.definition());
        }
        let delta = TypingDelta::between(
            self.decision_snapshots(),
            candidate.decision_snapshots(),
            |owner, span| (remap(owner), edit.map_span(span)),
        )
        .for_edit(
            edited,
            contract_changes(&self.sem, &candidate.sem, &definitions),
        );
        let outcome = AnnotationOutcome {
            target: target.clone(),
            annotated,
            previous: site.written.map(|(text, _)| text),
            edit,
            delta,
        };
        Ok((candidate, outcome))
    }

    /// Returns every place a type annotation can be written: parameters,
    /// `let` bindings, closure parameters, results, and constant values, in
    /// definition and source order, each with its stable
    /// [`AnnotationTarget`] and whether its type is written or inferred.
    #[must_use]
    pub fn annotation_sites(&self) -> Vec<AnnotationSite> {
        annotation::annotation_sites(&self.syntax, &self.ast)
    }

    /// Every typing decision with its verdict, severity, and codegen, as a
    /// [`TypingDelta`] compares them.
    #[must_use]
    pub fn decision_snapshots(&self) -> Vec<DecisionSnapshot> {
        self.typing
            .decisions()
            .map(|decision| DecisionSnapshot {
                id: typing_decision_object_id(decision),
                owner: decision.owner,
                site: decision.site,
                check: decision.check,
                verdict: decision.verdict,
                severity: self.typing.severity(decision),
                codegen: self.check_codegen(decision),
                span: decision.span,
            })
            .collect()
    }

    /// Compares these artifacts' typing decisions with `after`'s, compiled
    /// from the same source, such as after a typing or codegen policy
    /// change: verdicts do not change then, but severities and codegen can.
    #[must_use]
    pub fn typing_delta(&self, after: &Self) -> TypingDelta {
        TypingDelta::between(
            self.decision_snapshots(),
            after.decision_snapshots(),
            |owner, span| (owner, span),
        )
    }

    /// Truncates the live mutation log at `target` (or back to pristine when
    /// `None`) and rebuilds session state through candidate-and-swap.
    ///
    /// Rewind is an operation *on* the log, not an entry *in* it. The
    /// mutation log stays a forward transcript of domain mutations; the
    /// truncated tail is reported in the returned [`RewindOutcome`] but is
    /// never appended to the log.
    ///
    /// `target = Some(id)` requires `id` to name an entry currently in the
    /// live log; on success that entry and every earlier entry are
    /// retained, and the strict suffix is dropped. A target that does not
    /// name a live entry (because it was never assigned, or because it was
    /// dropped by a prior rewind) returns [`RewindError::TargetOutOfRange`].
    /// `target = None` retains no entries and returns the session to its
    /// pristine state. A no-op rewind (target names the current tail)
    /// succeeds without recompiling.
    ///
    /// On any failure the live session is left in its pre-rewind state.
    /// Mutation ids are stable session event ids: dropped ids are
    /// permanently retired and the next
    /// [`SessionArtifacts::apply_mutation`] gets the next never-used id,
    /// not a recycled one. The post-rewind log can carry a deliberate gap
    /// where a dropped id used to be.
    pub fn rewind_to(&mut self, target: Option<u32>) -> Result<RewindOutcome, RewindError> {
        let current_count = self.mutations.len();
        let retained_count = match target {
            None => 0,
            Some(id) => {
                // Stable session event ids mean the log can have gaps after
                // earlier rewinds, so a target id has to be looked up by
                // matching a live entry, not by treating the id as a log
                // index.
                let position = self
                    .mutations
                    .iter()
                    .position(|entry| entry.mutation_id == id)
                    .ok_or(RewindError::TargetOutOfRange {
                        target: id,
                        current_count,
                    })?;
                position + 1
            }
        };

        // No-op: target names the current tail; the log already has the
        // requested shape.
        if retained_count == current_count {
            return Ok(RewindOutcome {
                retained_count,
                dropped: Vec::new(),
                recompute_strategy: RecomputeStrategy::FullCandidateRebuild,
            });
        }

        let composed_source_text =
            compose_source_from_log(&self.pristine_source, &self.mutations[..retained_count])
                .ok_or(RewindError::CompositionFailed)?;
        let mut candidate_source_file = self.source.clone();
        candidate_source_file.source = composed_source_text;

        let candidate = compile_file_with_registries(
            &candidate_source_file,
            RuntimeMode::CompileOnly,
            self.grammar_registry,
            &self.host_registry,
            self.typing.config,
            self.codegen_policy,
            self.run_limits,
        );

        let runtime_layout = runtime_bridge::runtime_layout_from_sem(&candidate.sem);
        if let Err(error) = runtime_layout.validate() {
            return Err(RewindError::RuntimeValidationFailed { error });
        }

        let mut new_artifacts = candidate;
        new_artifacts.pristine_source = self.pristine_source.clone();
        new_artifacts.mutations = self.mutations[..retained_count].to_vec();
        // Preserve the stable id counter across rewind. Dropped ids are
        // permanently retired; the next apply_mutation gets
        // self.next_mutation_id, not a reused id.
        new_artifacts.next_mutation_id = self.next_mutation_id;

        // Log-driven retag: every retained session method gets its origin
        // restored from the retained log entry. Same machinery as the
        // apply path; the rebuild has no idea which methods came from
        // mutations without the log.
        new_artifacts.retag_session_methods();

        let dropped: Vec<AppliedMutation> = self.mutations[retained_count..].to_vec();
        *self = new_artifacts;

        Ok(RewindOutcome {
            retained_count,
            dropped,
            recompute_strategy: RecomputeStrategy::FullCandidateRebuild,
        })
    }

    /// Replays this session's mutation log against a new base source,
    /// returning the resulting ephemeral session and a per-entry report.
    ///
    /// Replay is prefix replay: log entries are applied in order, using
    /// each entry's *original* mutation id (so the ephemeral session's
    /// [`sem::MethodOrigin::Session`] markers match the original log),
    /// and the loop stops at the first failure. The returned
    /// [`ReplayOutcome`] carries the successfully applied entries, the
    /// failure (if any), and the ephemeral artifacts the caller may
    /// adopt.
    ///
    /// This method does not mutate `self`. The original session's log,
    /// pristine source, and artifacts are byte-for-byte unchanged
    /// regardless of replay outcome.
    ///
    /// `replay_against` deliberately does not silently skip failed entries.
    /// Skip-failed replay would change the meaning of a transcript
    /// ("this log applies modulo these gaps"); it can land later as an
    /// explicit named mode.
    #[must_use]
    pub fn replay_against(&self, new_source: &SourceFile) -> ReplayOutcome {
        let mut ephemeral = compile_file_with_registries(
            new_source,
            RuntimeMode::CompileOnly,
            self.grammar_registry,
            &self.host_registry,
            self.typing.config,
            self.codegen_policy,
            self.run_limits,
        );

        let mut applied: Vec<AppliedMutation> = Vec::new();
        let mut failed: Option<ReplayFailure> = None;

        for (log_index, entry) in self.mutations.iter().enumerate() {
            let request = entry.request.clone();
            match ephemeral.apply_session_mutation_with_id(request.clone(), entry.mutation_id) {
                Ok(_outcome) => {
                    // The ephemeral session's mutations vector just gained
                    // the new entry; mirror it into `applied` so callers
                    // do not need to dig into artifacts.mutations().
                    if let Some(last) = ephemeral.mutations.last() {
                        applied.push(last.clone());
                    }
                }
                Err(cause) => {
                    failed = Some(ReplayFailure {
                        mutation_id: entry.mutation_id,
                        log_index,
                        request,
                        cause,
                    });
                    break;
                }
            }
        }

        ReplayOutcome {
            applied,
            failed,
            artifacts: ephemeral,
        }
    }
}
