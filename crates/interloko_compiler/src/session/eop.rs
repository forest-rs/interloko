//! Environment Object Protocol (EOP) types, facets, and session environment projection.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use crate::annotation::{self, AnnotationSite, AnnotationTarget, DeclarationOrigin};
use crate::diagnostic::{Diagnostic, DiagnosticMessage};
use crate::grammar_frontend::{self, GrammarActivation, GrammarRule, LanguageEnvironment};
use crate::identity::{ArtifactKey, DefinitionId, SourceFileId};
use crate::incremental::QueryArtifact;
use crate::runtime as runtime_bridge;
use crate::syntax::Span;
use crate::{sem, typing};
use interloko_model::contract::Contract;
use interloko_runtime::{self as runtime, RuntimeLayout};

use super::*;

/// Stable identifier for an environment object projected by the session layer.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct EnvironmentObjectId(String);

impl EnvironmentObjectId {
    /// Creates an environment object id from a stable text form.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the stable text form of this id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EnvironmentObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Environment-level kind for a projected object.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EnvironmentKind {
    /// A named source file known to the session.
    SourceFile,
    /// A session-owned grammar frontend registry.
    GrammarRegistry,
    /// A language environment registered with the grammar frontend registry.
    RegisteredGrammarEnvironment,
    /// A staged grammar adapter registered with the grammar frontend registry.
    StagedGrammarAdapter,
    /// A registered staged grammar extension descriptor.
    GrammarExtension,
    /// A concrete staged grammar extension activation.
    GrammarExtensionActivation,
    /// A frontend form emitted by a staged grammar extension.
    GrammarExtensionEmission,
    /// A provenance rule charged to a staged grammar extension.
    GrammarExtensionProvenance,
    /// A language environment metaobject.
    LanguageEnvironment,
    /// A grammar metaobject.
    Grammar,
    /// A source-authored grammar package.
    GrammarPackage,
    /// A source-authored grammar resource file.
    GrammarResource,
    /// A direct grammar rule metaobject.
    GrammarRule,
    /// A deterministic action attached to a grammar rule.
    GrammarAction,
    /// An effective grammar rule after grammar-stack resolution.
    EffectiveGrammarRule,
    /// A grammar activation over a parse region.
    GrammarActivation,
    /// A staged source region parsed by a registered grammar adapter.
    StagedRegion,
    /// A semantic class metaobject.
    Class,
    /// A semantic slot metaobject.
    Slot,
    /// A semantic accessor metaobject.
    Accessor,
    /// A semantic generic function metaobject.
    Generic,
    /// A semantic method metaobject.
    Method,
    /// A direct function definition.
    Function,
    /// An immutable top-level constant definition.
    Constant,
    /// A semantic generic dispatch-site object.
    DispatchSite,
    /// A compiler diagnostic.
    Diagnostic,
    /// A runtime layout row.
    RuntimeLayoutRow,
    /// A query artifact.
    Artifact,
    /// A scalar function declared by the embedding host.
    HostFunction,
    /// An explicitly projected host-owned environment object.
    HostObject,
    /// One entry in the session's in-memory mutation log.
    Mutation,
    /// The session's soft typing configuration.
    TypingConfig,
    /// One soft typing decision about a residual runtime check.
    TypingDecision,
    /// The type contract of a function, generic, or method: what code
    /// compiled against it relies on.
    Contract,
    /// A parameter or `let` binding that can carry a type annotation.
    Binding,
    /// A function's or method's result, or a constant's value, which can
    /// carry a type annotation.
    DefinitionResult,
    /// The claim report of a function, method, or constant: what typing
    /// established, what generated code relies on, and which checks stay
    /// at run time and why ([`crate::claims`]).
    Claims,
}

impl EnvironmentKind {
    /// Returns the stable dump label for this environment kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SourceFile => "source-file",
            Self::GrammarRegistry => "grammar-registry",
            Self::RegisteredGrammarEnvironment => "registered-grammar-environment",
            Self::StagedGrammarAdapter => "staged-grammar-adapter",
            Self::GrammarExtension => "grammar-extension",
            Self::GrammarExtensionActivation => "grammar-extension-activation",
            Self::GrammarExtensionEmission => "grammar-extension-emission",
            Self::GrammarExtensionProvenance => "grammar-extension-provenance",
            Self::LanguageEnvironment => "language-environment",
            Self::Grammar => "grammar",
            Self::GrammarPackage => "grammar-package",
            Self::GrammarResource => "grammar-resource",
            Self::GrammarRule => "grammar-rule",
            Self::GrammarAction => "grammar-action",
            Self::EffectiveGrammarRule => "effective-grammar-rule",
            Self::GrammarActivation => "grammar-activation",
            Self::StagedRegion => "staged-region",
            Self::Class => "class",
            Self::Slot => "slot",
            Self::Accessor => "accessor",
            Self::Generic => "generic",
            Self::Method => "method",
            Self::Function => "function",
            Self::Constant => "constant",
            Self::DispatchSite => "dispatch-site",
            Self::Diagnostic => "diagnostic",
            Self::RuntimeLayoutRow => "runtime-layout-row",
            Self::Artifact => "artifact",
            Self::HostFunction => "host-function",
            Self::HostObject => "host-object",
            Self::Mutation => "mutation",
            Self::TypingConfig => "typing-config",
            Self::TypingDecision => "typing-decision",
            Self::Contract => "contract",
            Self::Binding => "binding",
            Self::DefinitionResult => "result",
            Self::Claims => "claims",
        }
    }
}

/// Origin of a projected environment object.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EnvironmentOrigin {
    /// The object is authored by Loko source.
    SourceAuthored,
    /// The object is declared by explicit host-backed metadata.
    HostBacked,
    /// The object is generated by compiler/session work.
    CompilerGenerated,
    /// The object is contributed by an explicit host projection adapter.
    HostProvided,
    /// The object was introduced by an in-memory session mutation.
    Session,
}

impl EnvironmentOrigin {
    /// Returns the stable dump label for this origin.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SourceAuthored => "source-authored",
            Self::HostBacked => "host-backed",
            Self::CompilerGenerated => "compiler-generated",
            Self::HostProvided => "host-provided",
            Self::Session => "session",
        }
    }
}

/// Storage ownership for a projected environment object.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EnvironmentStorage {
    /// The object is represented by Loko source definitions.
    SourceDefined,
    /// The object is represented by explicit host registry metadata.
    HostRegistry,
    /// The object is represented by an adapter-owned host slot bridge.
    HostAdapter,
    /// The object is represented by the grammar frontend registry.
    FrontendRegistry,
    /// The object is represented by cached compiler/session artifacts.
    CachedArtifact,
    /// The object is represented by host-owned state outside Interloko.
    HostOwned,
    /// The object lives only in the session's in-memory mutation log; it is
    /// not persisted, serialized, or carried across session boundaries.
    TransientInMemory,
}

impl EnvironmentStorage {
    /// Returns the stable dump label for this storage owner.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SourceDefined => "source-defined",
            Self::HostRegistry => "host-registry",
            Self::HostAdapter => "host-adapter",
            Self::FrontendRegistry => "frontend-registry",
            Self::CachedArtifact => "cached-artifact",
            Self::HostOwned => "host-owned",
            Self::TransientInMemory => "transient-in-memory",
        }
    }
}

/// Stable workbench affordance names for environment objects.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EnvironmentAffordance {
    /// Inspect this object.
    Inspect,
    /// Dump the CST/syntax stage.
    DumpSyntax,
    /// Dump the AST stage.
    DumpAst,
    /// Dump semantic IR.
    DumpSem,
    /// Dump MOP facts.
    DumpMop,
    /// Dump EOP facts.
    DumpEop,
    /// Dump lowered executable IR.
    DumpLowered,
    /// Dump `execution_tape` disassembly.
    DumpTape,
    /// Show generic dispatch information.
    ShowDispatch,
    /// Show runtime layout information.
    ShowRuntimeLayout,
    /// Show query artifact dependencies.
    ShowDependencies,
    /// Show documentation comments attached to an object.
    ShowDocumentation,
    /// Show the accessor for a slot.
    ShowAccessor,
    /// Show the slot read by an accessor.
    ShowSlot,
    /// Run executable code.
    Run,
    /// Edit a function or method body.
    EditBody,
    /// Add a method to a generic function.
    AddMethod,
    /// Show artifact reports.
    Artifacts,
    /// Diff two source versions.
    Diff,
    /// Open the source location for an object.
    OpenSource,
    /// Dump query artifacts.
    DumpArtifacts,
    /// Show the slots owned by a class.
    ShowSlots,
    /// Show the resolved grammar stack.
    ShowGrammarStack,
    /// Show grammars owned by a language environment or related to a grammar.
    ShowGrammars,
    /// Show direct rules projected by a grammar.
    ShowDirectRules,
    /// Show effective rules resolved for a grammar.
    ShowEffectiveRules,
    /// Show grammar activations for an environment or grammar.
    ShowActivations,
    /// Show a projected grammar rule.
    ShowGrammarRule,
    /// Show the structured expression for a grammar rule.
    ShowExpression,
    /// Show the deterministic action attached to a grammar rule.
    ShowAction,
    /// Show the captures consumed by a grammar action.
    ShowCaptures,
    /// Show the output shape produced by a grammar action.
    ShowActionOutput,
    /// Show parse provenance and grammar activations.
    ShowParseTrace,
    /// Show the primary/oracle parser shadow report.
    ShowParserShadow,
    /// Show registered language environments and staged grammar adapters.
    ShowGrammarRegistry,
    /// Show staged grammar extension descriptors and concrete emissions.
    ShowGrammarExtension,
    /// Show soft typing policy or one typing decision with its provenance.
    ShowTyping,
    /// Show the flow types of a definition's parameters, locals, and result,
    /// with their reasons.
    ShowTypes,
    /// Show the typing decisions whose reasons cite a contract.
    ShowDependents,
    /// Change the session's typing configuration, the severity each typing
    /// outcome is reported at. A session input, not a source mutation.
    SetTypingPolicy,
    /// Change the session's codegen policy. A session input, not a source
    /// mutation.
    SetCodegenPolicy,
    /// Write a type annotation on a binding or result: a source mutation
    /// that reports which typing decisions it changed.
    Annotate,
    /// Report what [`Self::Annotate`] would change without applying it.
    PreviewAnnotation,
    /// Report what would fail if a function, method, generic, or constant
    /// were strict, without changing it.
    PreviewStrict,
    /// Report what applying one of a strict error's fixes would change,
    /// without applying it: the [`Self::PreviewAnnotation`] of the
    /// annotation the fix writes.
    PreviewFix,
    /// Apply one of a strict error's fixes: the [`Self::Annotate`] mutation
    /// it names.
    ApplyFix,
    /// Show a definition's claim report: what typing established, what
    /// generated code relies on, which checks stay at run time and why,
    /// and what supports it ([`SessionArtifacts::claim_report`]).
    ShowClaims,
}

impl EnvironmentAffordance {
    /// Returns every stable environment affordance in canonical order.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::Inspect,
            Self::DumpSyntax,
            Self::DumpAst,
            Self::DumpSem,
            Self::DumpMop,
            Self::DumpEop,
            Self::DumpLowered,
            Self::DumpTape,
            Self::ShowDispatch,
            Self::ShowRuntimeLayout,
            Self::ShowDependencies,
            Self::ShowDocumentation,
            Self::ShowAccessor,
            Self::ShowSlot,
            Self::Run,
            Self::EditBody,
            Self::AddMethod,
            Self::Artifacts,
            Self::Diff,
            Self::OpenSource,
            Self::DumpArtifacts,
            Self::ShowSlots,
            Self::ShowGrammarStack,
            Self::ShowGrammars,
            Self::ShowDirectRules,
            Self::ShowEffectiveRules,
            Self::ShowActivations,
            Self::ShowGrammarRule,
            Self::ShowExpression,
            Self::ShowAction,
            Self::ShowCaptures,
            Self::ShowActionOutput,
            Self::ShowParseTrace,
            Self::ShowParserShadow,
            Self::ShowGrammarRegistry,
            Self::ShowGrammarExtension,
            Self::ShowTyping,
            Self::ShowTypes,
            Self::ShowDependents,
            Self::SetTypingPolicy,
            Self::SetCodegenPolicy,
            Self::Annotate,
            Self::PreviewAnnotation,
            Self::PreviewStrict,
            Self::PreviewFix,
            Self::ApplyFix,
            Self::ShowClaims,
        ]
    }

    /// Parses a stable environment affordance name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::all()
            .iter()
            .copied()
            .find(|affordance| affordance.as_str() == name)
    }

    /// Returns the stable affordance name used in EOP dumps.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::DumpSyntax => "dump-syntax",
            Self::DumpAst => "dump-ast",
            Self::DumpSem => "dump-sem",
            Self::DumpMop => "dump-mop",
            Self::DumpEop => "dump-eop",
            Self::DumpLowered => "dump-lowered",
            Self::DumpTape => "dump-tape",
            Self::ShowDispatch => "show-dispatch",
            Self::ShowRuntimeLayout => "show-runtime-layout",
            Self::ShowDependencies => "show-dependencies",
            Self::ShowDocumentation => "show-documentation",
            Self::ShowAccessor => "show-accessor",
            Self::ShowSlot => "show-slot",
            Self::Run => "run",
            Self::EditBody => "edit-body",
            Self::AddMethod => "add-method",
            Self::Artifacts => "artifacts",
            Self::Diff => "diff",
            Self::OpenSource => "open-source",
            Self::DumpArtifacts => "dump-artifacts",
            Self::ShowSlots => "show-slots",
            Self::ShowGrammarStack => "show-grammar-stack",
            Self::ShowGrammars => "show-grammars",
            Self::ShowDirectRules => "show-direct-rules",
            Self::ShowEffectiveRules => "show-effective-rules",
            Self::ShowActivations => "show-activations",
            Self::ShowGrammarRule => "show-grammar-rule",
            Self::ShowExpression => "show-expression",
            Self::ShowAction => "show-action",
            Self::ShowCaptures => "show-captures",
            Self::ShowActionOutput => "show-action-output",
            Self::ShowParseTrace => "show-parse-trace",
            Self::ShowParserShadow => "show-parser-shadow",
            Self::ShowGrammarRegistry => "show-grammar-registry",
            Self::ShowGrammarExtension => "show-grammar-extension",
            Self::ShowTyping => "show-typing",
            Self::ShowTypes => "show-types",
            Self::ShowDependents => "show-dependents",
            Self::SetTypingPolicy => "set-typing-policy",
            Self::SetCodegenPolicy => "set-codegen-policy",
            Self::Annotate => "annotate",
            Self::PreviewAnnotation => "preview-annotation",
            Self::PreviewStrict => "preview-strict",
            Self::PreviewFix => "preview-fix",
            Self::ApplyFix => "apply-fix",
            Self::ShowClaims => "show-claims",
        }
    }
}

/// Presentation hints for an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PresentationFacet {
    /// Human-facing stable title.
    pub title: String,
}

impl PresentationFacet {
    /// Creates a presentation facet with a stable title.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
        }
    }
}

/// Source provenance carried by an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceFacet {
    /// Source file that owns the source span, when the object is source-backed.
    pub source_file: Option<SourceFileId>,
    /// Stable source definition identity, when the object corresponds to one
    /// definition.
    pub definition: Option<DefinitionId>,
    /// Source span for this object, when the projection can identify one
    /// directly.
    pub span: Option<Span>,
}

impl SourceFacet {
    /// Creates a source facet.
    #[must_use]
    pub const fn new(
        source_file: Option<SourceFileId>,
        definition: Option<DefinitionId>,
        span: Option<Span>,
    ) -> Self {
        Self {
            source_file,
            definition,
            span,
        }
    }

    /// Creates an empty source facet for objects without source provenance.
    ///
    /// This is intentional for host-owned, runtime-only, and session-transient
    /// objects whose identity is real but not tied to a source span.
    #[must_use]
    pub const fn none() -> Self {
        Self::new(None, None, None)
    }
}

/// Documentation comments attached to an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocumentationFacet {
    /// Normalized leading `///` comment lines, without the marker.
    pub lines: Vec<String>,
}

impl DocumentationFacet {
    /// Creates a documentation facet from normalized lines.
    #[must_use]
    pub fn new(lines: Vec<String>) -> Self {
        Self { lines }
    }
}

/// Query artifacts related to an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactFacet {
    /// Stable artifact keys related to this object.
    pub keys: Vec<ArtifactKey>,
}

impl ArtifactFacet {
    /// Creates an artifact facet.
    #[must_use]
    pub fn new(keys: Vec<ArtifactKey>) -> Self {
        Self { keys }
    }
}

/// Action names exposed by an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffordanceFacet {
    /// Stable affordance names in presentation order.
    pub names: Vec<EnvironmentAffordance>,
}

impl AffordanceFacet {
    /// Creates an affordance facet.
    #[must_use]
    pub fn new(names: Vec<EnvironmentAffordance>) -> Self {
        Self { names }
    }

    /// Returns true when this facet exposes `name`.
    #[must_use]
    pub fn contains(&self, name: EnvironmentAffordance) -> bool {
        self.names.contains(&name)
    }
}

/// Executable behavior summary for an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionFacet {
    /// Stable detail text rendered after `execution`.
    pub detail: String,
}

impl ExecutionFacet {
    /// Creates an execution facet.
    #[must_use]
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

/// Inspection summary for an environment object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InspectionFacet {
    /// Stable detail text rendered after `inspection`.
    pub detail: String,
}

impl InspectionFacet {
    /// Creates an inspection facet.
    #[must_use]
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

/// Typed soft typing data carried by typing and contract environment
/// objects.
///
/// Consumers read these values directly instead of parsing inspection text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TypingFacet {
    /// The session's typing configuration and pass status.
    Config {
        /// Reporting policy in effect.
        config: typing::TypingConfig,
        /// Whether the pass ran.
        status: typing::TypingStatus,
    },
    /// One classified runtime check with the severity its policy assigns.
    Decision {
        /// The decision, keyed by owner definition and index.
        decision: typing::TypingDecision,
        /// Severity the configuration assigns to the decision.
        severity: typing::TypingSeverity,
        /// The rendered reason chain of each operand type, in operand order,
        /// as in the `because=` field of the typing dump.
        reasons: Vec<String>,
        /// What the verdict relies on outside its own body: cited contracts,
        /// then method sets and closed or sealed classes.
        /// [`SessionArtifacts::dependency_object_id`] names the EOP object
        /// of each.
        depends_on: Vec<typing::TypingDependency>,
        /// The closed-world assumptions the verdict relies on
        /// ([`typing::TypingDecision::assumes`]), each rendered as a
        /// sentence such as `sealed abstract class <shape> has exactly
        /// direct subclasses {<circle>, <square>}`.
        assumes: Vec<String>,
        /// What generated code does with the check.
        codegen: CheckCodegen,
    },
    /// A sealed class's contract: the closed world its sealing promises,
    /// which code compiled against it may rely on.
    SealedClass {
        /// The sealed class.
        class: sem::ClassId,
        /// Its direct subclasses and abstractness, as the source declares
        /// them.
        assumption: interloko_model::sealing::ClosedWorld,
    },
    /// A definition's type contract.
    Contract {
        /// The function, generic, or method the contract belongs to.
        definition: DefinitionId,
        /// Its parameters and results.
        contract: Contract,
    },
    /// A typing diagnostic and the decision it reports.
    Finding {
        /// The decision's EOP id, `typing:<definition>:s<n>`.
        decision: String,
        /// Why the decision's owner is strict, when it is.
        strict: Option<typing::StrictSource>,
        /// How the decision falls short of strict typing, when the finding
        /// is a strict error.
        violation: Option<typing::StrictViolation>,
        /// The fixes a strict error suggests, in order; empty otherwise.
        fixes: Vec<StrictFixOffer>,
    },
    /// A definition's claim report, in brief:
    /// [`SessionArtifacts::claim_report`] gives the whole report.
    Claims {
        /// The function, method, or constant.
        definition: DefinitionId,
        /// Counts over its check sites.
        tally: crate::claims::ClaimTally,
        /// Checks strict typing would reject in it.
        strict_unmet: usize,
    },
    /// A place a type annotation can be written.
    Annotation {
        /// The stable target.
        target: AnnotationTarget,
        /// What the target is.
        role: annotation::AnnotationRole,
        /// Whether its type is written or inferred.
        declaration: DeclarationOrigin,
        /// The written annotation, if any.
        annotation: Option<String>,
    },
}

/// Typed EOP record projected by the session or an explicit host adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvironmentObject {
    /// Stable environment object id.
    pub id: EnvironmentObjectId,
    /// Environment-level object kind.
    pub kind: EnvironmentKind,
    /// Meta-level class label for this environment object.
    pub meta_class: String,
    /// Where this object comes from.
    pub origin: EnvironmentOrigin,
    /// Who owns the object's current representation.
    pub storage: EnvironmentStorage,
    /// Presentation hints.
    pub presentation: PresentationFacet,
    /// Source provenance. Some projected objects intentionally carry an empty
    /// facet when they are host-owned, runtime-only, or session-transient.
    pub source: SourceFacet,
    /// Documentation comments associated with this object.
    pub documentation: DocumentationFacet,
    /// Related compiler artifacts.
    pub artifacts: ArtifactFacet,
    /// Supported environment actions.
    pub affordances: AffordanceFacet,
    /// Executable behavior summary, when applicable.
    pub execution: Option<ExecutionFacet>,
    /// Inspection details.
    pub inspection: InspectionFacet,
    /// Soft typing data for typing objects; `None` for every other kind.
    pub typing: Option<TypingFacet>,
}

/// Sink for structured environment object projection.
pub trait EnvironmentObjectSink {
    /// Emits one environment object.
    fn emit(&mut self, object: EnvironmentObject);
}

impl EnvironmentObjectSink for Vec<EnvironmentObject> {
    fn emit(&mut self, object: EnvironmentObject) {
        self.push(object);
    }
}

/// Explicit host-owned environment projection seam.
///
/// Implementors contribute host-owned objects into an EOP sink. This is
/// adapter-owned projection, not automatic runtime heap enumeration.
pub trait HostEnvironmentProvider {
    /// Projects host-owned environment objects into `sink`.
    fn project_environment(&self, sink: &mut dyn EnvironmentObjectSink);
}

pub(super) fn render_diagnostic_labels(diagnostic: &Diagnostic) -> String {
    let mut out = String::new();
    out.push('[');
    for (index, label) in diagnostic.labels.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let style = match label.style {
            crate::diagnostic::DiagnosticLabelStyle::Primary => "primary",
            crate::diagnostic::DiagnosticLabelStyle::Secondary => "secondary",
        };
        let _ = write!(out, "{style}:{}..{}", label.span.start, label.span.end);
        if let Some(message) = &label.message {
            let _ = write!(out, ":\"{message}\"");
        }
    }
    out.push(']');
    out
}

/// Projects one diagnostic. A typing finding also links its decision
/// (`decision=` and [`TypingFacet::Finding`]), and a strict error lists its
/// fixes, with `preview-fix` and `apply-fix` when an annotation makes one.
pub(super) fn project_diagnostic(
    artifacts: &SessionArtifacts,
    index: usize,
    diagnostic: &Diagnostic,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let id = format!("diagnostic:d{index}");
    let mut affordances = Vec::from([Aff::Inspect, Aff::OpenSource, Aff::DumpSem, Aff::DumpEop]);
    let mut inspection = format!(
        "code={} severity={:?} span={}..{} labels={} args={}",
        diagnostic.code,
        diagnostic.severity,
        diagnostic.span.start,
        diagnostic.span.end,
        render_diagnostic_labels(diagnostic),
        render_diagnostic_args(diagnostic)
    );
    let finding = artifacts.finding_decision(&id).map(|decision| {
        let fixes = artifacts.strict_fixes(decision);
        let _ = write!(
            inspection,
            " decision={}",
            typing_decision_object_id(decision)
        );
        for (index, offer) in fixes.iter().enumerate() {
            let _ = write!(inspection, " fix{index}=\"{}\"", offer.description);
            if let Some((target, type_source)) = &offer.annotation {
                let _ = write!(inspection, "@{target}:{type_source}");
            }
        }
        affordances.push(Aff::ShowTyping);
        if fixes.iter().any(|offer| offer.annotation.is_some()) {
            affordances.extend([Aff::PreviewFix, Aff::ApplyFix]);
        }
        TypingFacet::Finding {
            decision: typing_decision_object_id(decision),
            strict: artifacts.typing.strictness(decision.owner),
            violation: artifacts.typing.strict_violation(decision),
            fixes,
        }
    });
    let mut object = environment_object(EnvironmentObjectParts {
        id,
        kind: EnvironmentKind::Diagnostic,
        meta_class: "<diagnostic>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: diagnostic.code.to_string(),
        affordances,
        execution: None,
        inspection,
    });
    object.typing = finding;
    sink.emit(object);
}

pub(super) fn render_diagnostic_args(diagnostic: &Diagnostic) -> String {
    let mut out = String::new();
    out.push('[');
    for (index, arg) in diagnostic.args.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let _ = write!(out, "{}={}", arg.name, arg.value.render());
    }
    out.push(']');
    out
}

pub(super) struct EnvironmentObjectParts {
    id: String,
    kind: EnvironmentKind,
    meta_class: &'static str,
    origin: EnvironmentOrigin,
    storage: EnvironmentStorage,
    title: String,
    affordances: Vec<EnvironmentAffordance>,
    execution: Option<String>,
    inspection: String,
}

pub(super) fn environment_object(parts: EnvironmentObjectParts) -> EnvironmentObject {
    EnvironmentObject {
        id: EnvironmentObjectId::new(parts.id),
        kind: parts.kind,
        meta_class: parts.meta_class.to_string(),
        origin: parts.origin,
        storage: parts.storage,
        presentation: PresentationFacet::new(parts.title),
        source: SourceFacet::none(),
        documentation: DocumentationFacet::new(Vec::new()),
        artifacts: ArtifactFacet::new(Vec::new()),
        affordances: AffordanceFacet::new(parts.affordances),
        execution: parts.execution.map(ExecutionFacet::new),
        inspection: InspectionFacet::new(parts.inspection),
        typing: None,
    }
}

pub(super) fn project_session_environment(
    artifacts: &SessionArtifacts,
    output: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let module = &artifacts.sem;
    let runtime = runtime_bridge::runtime_layout_from_sem(module);
    let mut objects = Vec::new();
    let sink: &mut dyn EnvironmentObjectSink = &mut objects;
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("source:{}", artifacts.source.id),
        kind: EnvironmentKind::SourceFile,
        meta_class: "<source-file>",
        origin: EnvironmentOrigin::SourceAuthored,
        storage: EnvironmentStorage::SourceDefined,
        title: artifacts.source.name.clone(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpSyntax,
            Aff::DumpAst,
            Aff::DumpSem,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::DumpLowered,
            Aff::DumpTape,
            Aff::Artifacts,
            Aff::Diff,
            Aff::ShowGrammarStack,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "source-file={} bytes={}",
            artifacts.source.id,
            artifacts.source.source.len()
        ),
    }));

    project_grammar_registry(artifacts, sink);
    project_environment_grammar(artifacts, sink);

    for class in &module.classes {
        project_environment_class(module, &runtime, sink, class);
    }
    for generic in &module.generics {
        project_environment_generic(module, sink, generic);
    }
    for method in &module.methods {
        project_environment_method(module, sink, method);
    }
    for function in &module.functions {
        project_environment_function(module, sink, function);
    }
    for function in &module.host_functions {
        project_environment_host_function(module, sink, function);
    }
    for constant in &module.constants {
        project_environment_constant(module, sink, constant);
    }
    let dispatch_sites = artifacts.dispatch_sites();
    for site in &dispatch_sites {
        project_environment_dispatch_site(module, sink, site);
    }
    project_typing(artifacts, &dispatch_sites, sink);
    project_contracts(artifacts, sink);
    project_claims(artifacts, sink);
    project_annotation_sites(artifacts, sink);
    for entry in artifacts.mutations() {
        project_environment_mutation(module, sink, entry);
    }
    for (index, diagnostic) in artifacts.diagnostics.iter().enumerate() {
        project_diagnostic(artifacts, index, diagnostic, sink);
    }
    for (index, class) in runtime.classes().iter().enumerate() {
        project_environment_runtime_class(module, sink, index, class);
    }
    for report in artifacts.artifact_reports() {
        let artifact = artifact_label(report.artifact);
        sink.emit(environment_object(EnvironmentObjectParts {
            id: format!("artifact:{}", report.key),
            kind: EnvironmentKind::Artifact,
            meta_class: "<query-artifact>",
            origin: EnvironmentOrigin::CompilerGenerated,
            storage: EnvironmentStorage::CachedArtifact,
            title: artifact.clone(),
            affordances: Vec::from([Aff::Inspect, Aff::ShowDependencies, Aff::DumpArtifacts]),
            execution: None,
            inspection: format!("key={} artifact={artifact}", report.key),
        }));
    }
    for mut object in objects {
        enrich_environment_object(artifacts, &mut object);
        output.emit(object);
    }
}

pub(super) fn enrich_environment_object(
    artifacts: &SessionArtifacts,
    object: &mut EnvironmentObject,
) {
    let source_file = artifacts.source.id;
    match object.kind {
        EnvironmentKind::SourceFile => {
            object.source = SourceFacet::new(
                Some(source_file),
                None,
                Some(Span::new(0, artifacts.source.source.len())),
            );
            object.artifacts = artifact_facet(source_file, &[QueryArtifact::Source]);
        }
        EnvironmentKind::Class => {
            if let Some(class) = object_index(object.id.as_str(), "class:c")
                .and_then(|index| artifacts.sem.classes.get(index))
            {
                object.source =
                    SourceFacet::new(Some(source_file), Some(class.definition), Some(class.span));
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::Bind,
                        QueryArtifact::LoweredModule,
                        QueryArtifact::TapeProgram,
                    ],
                );
            }
        }
        EnvironmentKind::Slot | EnvironmentKind::Accessor => {
            if let Some((class_index, slot_index)) = slot_object_indices(object.id.as_str())
                && let Some(slot) = artifacts
                    .sem
                    .classes
                    .get(class_index)
                    // EOP slot/accessor ids address effective layout slots, so
                    // inherited slots still resolve through the selected class.
                    .and_then(|class| class.effective_slots.get(slot_index))
            {
                object.source =
                    SourceFacet::new(Some(source_file), Some(slot.definition), Some(slot.span));
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::Bind,
                        QueryArtifact::LoweredModule,
                        QueryArtifact::TapeProgram,
                    ],
                );
            }
        }
        EnvironmentKind::Generic => {
            if let Some(generic) = object_index(object.id.as_str(), "generic:g")
                .and_then(|index| artifacts.sem.generics.get(index))
            {
                object.source = SourceFacet::new(
                    Some(source_file),
                    Some(generic.definition),
                    Some(generic.span),
                );
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::Bind,
                        QueryArtifact::GenericDispatcher(generic.definition),
                        QueryArtifact::LoweredModule,
                        QueryArtifact::TapeProgram,
                    ],
                );
            }
        }
        EnvironmentKind::Method => {
            if let Some(method) = object_index(object.id.as_str(), "method:m")
                .and_then(|index| artifacts.sem.methods.get(index))
            {
                object.source = SourceFacet::new(
                    Some(source_file),
                    Some(method.definition),
                    Some(method.span),
                );
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::Bind,
                        QueryArtifact::MethodLookup(method.definition),
                        QueryArtifact::MethodLowering(method.definition),
                        QueryArtifact::MethodTape(method.definition),
                        QueryArtifact::LoweredModule,
                        QueryArtifact::TapeProgram,
                    ],
                );
            }
        }
        EnvironmentKind::Function => {
            if let Some(function) = object_index(object.id.as_str(), "function:f")
                .and_then(|index| artifacts.sem.functions.get(index))
            {
                object.source = SourceFacet::new(
                    Some(source_file),
                    Some(function.definition),
                    Some(function.span),
                );
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::Bind,
                        QueryArtifact::LoweredModule,
                        QueryArtifact::TapeProgram,
                        QueryArtifact::RuntimeResult,
                    ],
                );
            }
        }
        EnvironmentKind::Constant => {
            if let Some(constant) = object_index(object.id.as_str(), "constant:k")
                .and_then(|index| artifacts.sem.constants.get(index))
            {
                object.source = SourceFacet::new(
                    Some(source_file),
                    Some(constant.definition),
                    Some(constant.span),
                );
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::Bind,
                        QueryArtifact::LoweredModule,
                        QueryArtifact::TapeProgram,
                    ],
                );
            }
        }
        EnvironmentKind::DispatchSite => {
            if let Some(site) = artifacts
                .dispatch_sites()
                .into_iter()
                .find(|site| site.id == object.id.as_str())
            {
                object.source = SourceFacet::new(
                    Some(source_file),
                    Some(site.owner.definition),
                    Some(site.span),
                );
                object.artifacts = ArtifactFacet::new(
                    site.related_artifacts
                        .iter()
                        .map(|report| report.key)
                        .collect(),
                );
            }
        }
        EnvironmentKind::TypingConfig => {
            object.artifacts = artifact_facet(
                source_file,
                &[
                    QueryArtifact::TypingConfig,
                    QueryArtifact::CodegenPolicy,
                    QueryArtifact::Typing,
                ],
            );
        }
        // Contract and annotation objects carry their source and artifact
        // facets from projection.
        EnvironmentKind::Contract
        | EnvironmentKind::Binding
        | EnvironmentKind::DefinitionResult
        | EnvironmentKind::Claims => {}
        EnvironmentKind::TypingDecision => {
            if let Some(TypingFacet::Decision { decision, .. }) = &object.typing {
                object.source =
                    SourceFacet::new(Some(source_file), Some(decision.owner), Some(decision.span));
                object.artifacts = artifact_facet(
                    source_file,
                    &[
                        QueryArtifact::DefinitionTyping(decision.owner),
                        QueryArtifact::Typing,
                    ],
                );
            }
        }
        EnvironmentKind::Diagnostic => {
            if let Some(diagnostic) = object_index(object.id.as_str(), "diagnostic:d")
                .and_then(|index| artifacts.diagnostics.get(index))
            {
                object.source = SourceFacet::new(Some(source_file), None, Some(diagnostic.span));
            }
            object.artifacts = artifact_facet(source_file, &[QueryArtifact::Diagnostics]);
        }
        EnvironmentKind::Artifact => {
            if let Some(report) = artifacts
                .artifact_reports()
                .into_iter()
                .find(|report| object.id.as_str() == format!("artifact:{}", report.key))
            {
                object.artifacts = ArtifactFacet::new(Vec::from([report.key]));
            }
        }
        EnvironmentKind::HostFunction => {
            object.artifacts = artifact_facet(
                source_file,
                &[
                    QueryArtifact::Bind,
                    QueryArtifact::LoweredModule,
                    QueryArtifact::TapeProgram,
                ],
            );
        }
        EnvironmentKind::GrammarRegistry
        | EnvironmentKind::RegisteredGrammarEnvironment
        | EnvironmentKind::StagedGrammarAdapter
        | EnvironmentKind::GrammarExtension => {
            object.artifacts = artifact_facet(
                source_file,
                &[
                    QueryArtifact::EnvironmentResolution,
                    QueryArtifact::GrammarStack,
                ],
            );
        }
        EnvironmentKind::LanguageEnvironment
        | EnvironmentKind::Grammar
        | EnvironmentKind::GrammarPackage
        | EnvironmentKind::GrammarResource => {
            object.artifacts = artifact_facet(
                source_file,
                &[QueryArtifact::GrammarStack, QueryArtifact::GrammarParse],
            );
        }
        EnvironmentKind::GrammarRule | EnvironmentKind::GrammarAction => {
            if let Some(rule) = artifacts.grammar_parse.rules.iter().find(|rule| {
                grammar_frontend::grammar_rule_object_id(rule) == object.id.as_str()
                    || grammar_frontend::grammar_action_object_id(rule).as_deref()
                        == Some(object.id.as_str())
            }) {
                object.source =
                    SourceFacet::new(Some(source_file), None, rule.projection.source_span);
                object.artifacts = artifact_facet(
                    source_file,
                    &[QueryArtifact::GrammarStack, QueryArtifact::GrammarParse],
                );
            }
        }
        EnvironmentKind::EffectiveGrammarRule => {
            object.artifacts = artifact_facet(
                source_file,
                &[QueryArtifact::GrammarStack, QueryArtifact::GrammarParse],
            );
        }
        EnvironmentKind::GrammarActivation => {
            if let Some(activation) =
                artifacts
                    .grammar_parse
                    .activations
                    .iter()
                    .find(|activation| {
                        grammar_frontend::grammar_activation_object_id(activation)
                            == object.id.as_str()
                    })
            {
                object.source = SourceFacet::new(Some(source_file), None, Some(activation.span));
            }
            object.artifacts = artifact_facet(
                source_file,
                &[QueryArtifact::GrammarStack, QueryArtifact::GrammarParse],
            )
        }
        EnvironmentKind::StagedRegion => {
            if let Some(region) = artifacts
                .grammar_parse
                .staged_regions
                .iter()
                .find(|region| {
                    grammar_frontend::staged_parse_region_object_id(region) == object.id.as_str()
                })
            {
                object.source = SourceFacet::new(Some(source_file), None, Some(region.source_span));
            }
            object.artifacts = artifact_facet(
                source_file,
                &[QueryArtifact::GrammarStack, QueryArtifact::GrammarParse],
            )
        }
        EnvironmentKind::GrammarExtensionActivation => {
            if let Some(activation) =
                artifacts
                    .grammar_parse
                    .extension_activations
                    .iter()
                    .find(|activation| {
                        grammar_frontend::grammar_extension_activation_object_id(activation)
                            == object.id.as_str()
                    })
            {
                object.source =
                    SourceFacet::new(Some(source_file), None, Some(activation.source_span));
            }
            object.artifacts = artifact_facet(source_file, &[QueryArtifact::GrammarParse]);
        }
        EnvironmentKind::GrammarExtensionEmission | EnvironmentKind::GrammarExtensionProvenance => {
            if let Some(span) = grammar_extension_object_source_span(artifacts, object) {
                object.source = SourceFacet::new(Some(source_file), None, Some(span));
            }
            object.artifacts = artifact_facet(source_file, &[QueryArtifact::GrammarParse]);
        }
        EnvironmentKind::RuntimeLayoutRow
        | EnvironmentKind::HostObject
        | EnvironmentKind::Mutation => {}
    }

    if object.origin == EnvironmentOrigin::SourceAuthored
        && object.source.source_file == Some(source_file)
        && let Some(span) = object.source.span
    {
        object.documentation =
            DocumentationFacet::new(leading_doc_comments_for_span(&artifacts.syntax, span));
    }
    if !object.documentation.lines.is_empty()
        && !object
            .affordances
            .contains(EnvironmentAffordance::ShowDocumentation)
    {
        object
            .affordances
            .names
            .push(EnvironmentAffordance::ShowDocumentation);
    }
}

pub(super) fn grammar_extension_object_source_span(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> Option<Span> {
    artifacts
        .grammar_parse
        .extension_emissions
        .iter()
        .find(|emission| {
            grammar_frontend::grammar_extension_emission_object_id(emission) == object.id.as_str()
        })
        .map(|emission| emission.source_span)
        .or_else(|| {
            artifacts
                .grammar_parse
                .extension_provenance
                .iter()
                .find(|provenance| {
                    grammar_frontend::grammar_extension_provenance_object_id(provenance)
                        == object.id.as_str()
                })
                .and_then(|provenance| {
                    artifacts
                        .grammar_parse
                        .extension_activations
                        .iter()
                        .find(|activation| {
                            activation.activation == provenance.activation
                                && activation.object_slug == provenance.object_slug
                        })
                        .map(|activation| activation.source_span)
                })
        })
}

pub(super) fn artifact_facet(
    source_file: SourceFileId,
    artifacts: &[QueryArtifact],
) -> ArtifactFacet {
    ArtifactFacet::new(
        artifacts
            .iter()
            .map(|artifact| artifact.key(source_file))
            .collect(),
    )
}

pub(super) fn object_index(id: &str, prefix: &str) -> Option<usize> {
    id.strip_prefix(prefix)?.parse().ok()
}

pub(super) fn slot_object_indices(id: &str) -> Option<(usize, usize)> {
    let suffix = id
        .strip_prefix("slot:c")
        .or_else(|| id.strip_prefix("accessor:c"))?;
    let (class, slot) = suffix.split_once(".s")?;
    Some((class.parse().ok()?, slot.parse().ok()?))
}

pub(super) fn project_grammar_registry(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let environments = artifacts.grammar_registry.environment_slugs();
    let adapters = artifacts.grammar_registry.staged_adapter_names();
    sink.emit(environment_object(EnvironmentObjectParts {
        id: "grammar-registry:session".into(),
        kind: EnvironmentKind::GrammarRegistry,
        meta_class: "<grammar-registry>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::FrontendRegistry,
        title: "session grammar registry".into(),
        affordances: Vec::from([Aff::Inspect, Aff::DumpEop, Aff::ShowGrammarRegistry]),
        execution: None,
        inspection: format!(
            "role=host-catalog-plumbing environments=[{}] staged-adapters=[{}]",
            environments.join(","),
            adapters.join(",")
        ),
    }));

    for provider in artifacts.grammar_registry.environment_providers() {
        project_registered_grammar_environment(sink, *provider);
    }
    for adapter in artifacts.grammar_registry.staged_adapters() {
        project_staged_grammar_adapter(sink, *adapter);
    }
    for descriptor in artifacts.grammar_registry.extension_descriptors() {
        project_grammar_extension_descriptor(sink, &descriptor);
    }
}

pub(super) fn project_registered_grammar_environment(
    sink: &mut dyn EnvironmentObjectSink,
    provider: &'static dyn grammar_frontend::GrammarEnvironmentProvider,
) {
    use EnvironmentAffordance as Aff;

    let records = provider.records();
    let grammar_names = records
        .grammars
        .iter()
        .map(|grammar| grammar.slug.as_str())
        .collect::<Vec<_>>()
        .join(",");
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!(
            "registered-grammar-environment:{}",
            provider.environment_slug()
        ),
        kind: EnvironmentKind::RegisteredGrammarEnvironment,
        meta_class: "<registered-grammar-environment>",
        origin: registered_environment_origin(provider.environment_slug()),
        storage: EnvironmentStorage::FrontendRegistry,
        title: provider.environment_name().into(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarRegistry,
            Aff::ShowGrammars,
        ]),
        execution: None,
        inspection: format!(
            "role=registered-environment-template slug={} name={} discovers-staged-regions={} grammars=[{}]",
            provider.environment_slug(),
            provider.environment_name(),
            provider.discovers_staged_regions(),
            grammar_names
        ),
    }));
}

pub(super) fn registered_environment_origin(slug: &str) -> EnvironmentOrigin {
    if slug == grammar_frontend::BASE_LOKO_ENVIRONMENT_SLUG {
        EnvironmentOrigin::CompilerGenerated
    } else {
        EnvironmentOrigin::HostProvided
    }
}

pub(super) fn project_staged_grammar_adapter(
    sink: &mut dyn EnvironmentObjectSink,
    adapter: &'static dyn grammar_frontend::StagedGrammarAdapter,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("staged-grammar-adapter:{}", adapter.adapter_name()),
        kind: EnvironmentKind::StagedGrammarAdapter,
        meta_class: "<staged-grammar-adapter>",
        origin: EnvironmentOrigin::HostProvided,
        storage: EnvironmentStorage::FrontendRegistry,
        title: adapter.grammar_name().into(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpEop,
            Aff::ShowGrammarRegistry,
            Aff::ShowGrammarExtension,
        ]),
        execution: None,
        inspection: format!(
            "role=host-adapter-implementation name={} grammar={} root-rule={} capabilities=[{}] emits=[{}] provenance-rules=[{}]",
            adapter.adapter_name(),
            adapter.grammar_slug(),
            adapter.root_rule(),
            render_extension_capabilities(adapter.required_capabilities()),
            adapter.emitted_form_kinds().join(","),
            adapter.provenance_rule_names().join(",")
        ),
    }));
}

pub(super) fn project_grammar_extension_descriptor(
    sink: &mut dyn EnvironmentObjectSink,
    descriptor: &grammar_frontend::GrammarExtensionDescriptor,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::grammar_extension_object_id(descriptor),
        kind: EnvironmentKind::GrammarExtension,
        meta_class: "<grammar-extension>",
        origin: EnvironmentOrigin::HostProvided,
        storage: EnvironmentStorage::FrontendRegistry,
        title: descriptor.grammar_name.clone(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpEop,
            Aff::ShowGrammarRegistry,
            Aff::ShowGrammarExtension,
        ]),
        execution: None,
        inspection: format!(
            "role=grammar-extension-descriptor adapter={} grammar={} activation={:?} region={:?} end={:?} accepts={:?} capabilities=[{}] emits=[{}] provenance-rules=[{}]",
            descriptor.adapter,
            descriptor.grammar_slug,
            descriptor.activation_directive,
            descriptor.region_start_directive,
            descriptor.region_end_directive,
            descriptor.accepted_region,
            render_extension_capabilities(&descriptor.capabilities),
            descriptor.emitted_form_kinds.join(","),
            descriptor.provenance_rule_names.join(",")
        ),
    }));
}

pub(super) fn project_environment_grammar(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let report = &artifacts.grammar_parse;
    project_language_environment(artifacts, sink, &report.environment);
    for grammar in &report.grammars {
        project_grammar_package(artifacts, sink, grammar);
        let id = grammar_frontend::grammar_object_id(grammar);
        sink.emit(environment_object(EnvironmentObjectParts {
            id,
            kind: EnvironmentKind::Grammar,
            meta_class: "<grammar>",
            origin: grammar_origin(grammar),
            storage: EnvironmentStorage::CachedArtifact,
            title: grammar.name.clone(),
            affordances: Vec::from([
                Aff::Inspect,
                Aff::DumpMop,
                Aff::DumpEop,
                Aff::ShowGrammars,
                Aff::ShowDirectRules,
                Aff::ShowEffectiveRules,
                Aff::ShowActivations,
                Aff::ShowGrammarStack,
                Aff::ShowParseTrace,
            ]),
            execution: None,
            inspection: format!(
                "id={} slug={} name={} extends=[{}] direct-rules={} effective-rules={} activations={}",
                grammar.id,
                grammar.slug,
                grammar.name,
                render_grammar_extends(&artifacts.grammar_parse, grammar),
                grammar.direct_rules.len(),
                grammar.effective_rules.len(),
                report
                    .activations
                    .iter()
                    .filter(|activation| activation.grammar == grammar.id)
                    .count()
            ),
        }));
    }
    for rule in &report.rules {
        project_grammar_rule(sink, rule);
        if rule.action.is_some() {
            project_grammar_action(sink, rule);
        }
    }
    for rule in &report.effective_rules {
        project_effective_grammar_rule(sink, rule);
    }
    for activation in &report.activations {
        project_grammar_activation(sink, activation);
    }
    for region in &report.staged_regions {
        project_staged_parse_region(sink, region);
    }
    for activation in &report.extension_activations {
        project_grammar_extension_activation(sink, activation);
    }
    for emission in &report.extension_emissions {
        project_grammar_extension_emission(artifacts, sink, emission);
    }
    for provenance in &report.extension_provenance {
        project_grammar_extension_provenance(sink, provenance);
    }
}

pub(super) fn project_grammar_package(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
    grammar: &grammar_frontend::Grammar,
) {
    use EnvironmentAffordance as Aff;

    let resources = grammar_resource_paths(artifacts, grammar);
    if resources.is_empty() {
        return;
    }
    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_package_object_id(grammar),
        kind: EnvironmentKind::GrammarPackage,
        meta_class: "<grammar-package>",
        origin: EnvironmentOrigin::SourceAuthored,
        storage: EnvironmentStorage::FrontendRegistry,
        title: format!("{} grammar package", grammar.slug),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammars,
            Aff::ShowDirectRules,
            Aff::ShowGrammarStack,
        ]),
        execution: None,
        inspection: format!(
            "grammar={} resources=[{}] direct-rules={} actions={}",
            grammar.id,
            resources.join(","),
            grammar.direct_rules.len(),
            artifacts
                .grammar_parse
                .rules
                .iter()
                .filter(|rule| rule.grammar == grammar.id && rule.action.is_some())
                .count()
        ),
    }));
    for resource in resources {
        sink.emit(environment_object(EnvironmentObjectParts {
            id: grammar_resource_object_id(grammar, &resource),
            kind: EnvironmentKind::GrammarResource,
            meta_class: "<grammar-resource>",
            origin: EnvironmentOrigin::SourceAuthored,
            storage: EnvironmentStorage::FrontendRegistry,
            title: resource.clone(),
            affordances: Vec::from([
                Aff::Inspect,
                Aff::DumpMop,
                Aff::DumpEop,
                Aff::ShowDirectRules,
                Aff::ShowExpression,
            ]),
            execution: None,
            inspection: format!(
                "grammar={} package={} resource={} rules={}",
                grammar.id,
                grammar_package_object_id(grammar),
                resource,
                artifacts
                    .grammar_parse
                    .rules
                    .iter()
                    .filter(|rule| rule.grammar == grammar.id
                        && grammar_rule_resource_path(rule).as_deref() == Some(resource.as_str()))
                    .count()
            ),
        }));
    }
}

pub(super) fn project_language_environment(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
    environment: &LanguageEnvironment,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::language_environment_object_id(environment),
        kind: EnvironmentKind::LanguageEnvironment,
        meta_class: "<language-environment>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: environment.name.clone(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammars,
            Aff::ShowActivations,
            Aff::ShowGrammarStack,
            Aff::ShowParseTrace,
            Aff::ShowParserShadow,
        ]),
        execution: None,
        inspection: format!(
            "id={} slug={} name={} grammar-stack={} grammars=[{}] activations={}",
            environment.id,
            environment.slug,
            environment.name,
            environment.grammar_stack.len(),
            environment
                .grammar_stack
                .iter()
                .filter_map(|grammar_id| artifacts
                    .grammar_parse
                    .grammars
                    .iter()
                    .find(|grammar| grammar.id == *grammar_id))
                .map(|grammar| grammar.slug.as_str())
                .collect::<Vec<_>>()
                .join(","),
            artifacts.grammar_parse.activations.len()
        ),
    }));
}

pub(super) fn grammar_origin(grammar: &grammar_frontend::Grammar) -> EnvironmentOrigin {
    if grammar.slug == grammar_frontend::BASE_LOKO_ENVIRONMENT_SLUG {
        EnvironmentOrigin::CompilerGenerated
    } else {
        EnvironmentOrigin::HostProvided
    }
}

pub(super) fn project_grammar_rule(sink: &mut dyn EnvironmentObjectSink, rule: &GrammarRule) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::grammar_rule_object_id(rule),
        kind: EnvironmentKind::GrammarRule,
        meta_class: "<grammar-rule>",
        origin: grammar_rule_origin(rule),
        storage: EnvironmentStorage::CachedArtifact,
        title: rule.name.clone(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarRule,
            Aff::ShowExpression,
            Aff::ShowAction,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "id={} grammar={} origin={} location={} expression=\"{}\" data={}",
            rule.id,
            rule.grammar,
            rule.projection.origin,
            rule.projection.location,
            rule.expression,
            rule.expression_data
        ),
    }));
}

pub(super) fn project_grammar_action(sink: &mut dyn EnvironmentObjectSink, rule: &GrammarRule) {
    use EnvironmentAffordance as Aff;

    let Some(action) = &rule.action else {
        return;
    };
    let Some(id) = grammar_frontend::grammar_action_object_id(rule) else {
        return;
    };
    sink.emit(environment_object(EnvironmentObjectParts {
        id,
        kind: EnvironmentKind::GrammarAction,
        meta_class: "<grammar-action>",
        origin: grammar_rule_origin(rule),
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("{} for {}", action.name, rule.name),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowAction,
            Aff::ShowCaptures,
            Aff::ShowActionOutput,
            Aff::ShowExpression,
        ]),
        execution: None,
        inspection: format!(
            "rule={} action={} args={} expression={}",
            grammar_frontend::grammar_rule_object_id(rule),
            action.name,
            action.args.len(),
            grammar_frontend::grammar_action_source_data(action)
        ),
    }));
}

pub(super) fn project_effective_grammar_rule(
    sink: &mut dyn EnvironmentObjectSink,
    rule: &grammar_frontend::EffectiveGrammarRule,
) {
    use EnvironmentAffordance as Aff;

    let overridden = rule
        .overridden_rule
        .map_or_else(|| "none".to_string(), |rule| rule.to_string());
    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::effective_grammar_rule_object_id(rule),
        kind: EnvironmentKind::EffectiveGrammarRule,
        meta_class: "<effective-grammar-rule>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: rule.name.clone(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarRule,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "id={} grammar={} selected-rule={} selected-rule-grammar={} resolution={} overridden-rule={}",
            rule.id,
            rule.grammar,
            rule.selected_rule,
            rule.selected_rule_grammar,
            rule.resolution.as_str(),
            overridden
        ),
    }));
}

pub(super) fn grammar_rule_origin(rule: &GrammarRule) -> EnvironmentOrigin {
    match rule.projection.origin {
        grammar_frontend::ProjectionOrigin::TrustedHostFixture => EnvironmentOrigin::HostProvided,
        grammar_frontend::ProjectionOrigin::SourceAuthored => EnvironmentOrigin::SourceAuthored,
        grammar_frontend::ProjectionOrigin::CompilerProjected
        | grammar_frontend::ProjectionOrigin::CompilerProjectedPrototype => {
            EnvironmentOrigin::CompilerGenerated
        }
    }
}

pub(super) fn grammar_package_object_id(grammar: &grammar_frontend::Grammar) -> String {
    format!("grammar-package:{}", grammar.slug)
}

pub(super) fn grammar_resource_object_id(
    grammar: &grammar_frontend::Grammar,
    resource: &str,
) -> String {
    format!("grammar-resource:{}/{resource}", grammar.slug)
}

pub(super) fn grammar_resource_paths(
    artifacts: &SessionArtifacts,
    grammar: &grammar_frontend::Grammar,
) -> Vec<String> {
    let mut resources = Vec::new();
    for rule in artifacts
        .grammar_parse
        .rules
        .iter()
        .filter(|rule| rule.grammar == grammar.id)
    {
        if let Some(resource) = grammar_rule_resource_path(rule)
            && !resources.contains(&resource)
        {
            resources.push(resource);
        }
    }
    resources
}

pub(super) fn grammar_rule_resource_path(rule: &GrammarRule) -> Option<String> {
    let suffix = rule.projection.location.strip_prefix("resource:")?;
    let (resource, _) = suffix.rsplit_once('/')?;
    Some(resource.to_string())
}

pub(super) fn project_grammar_activation(
    sink: &mut dyn EnvironmentObjectSink,
    activation: &GrammarActivation,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::grammar_activation_object_id(activation),
        kind: EnvironmentKind::GrammarActivation,
        meta_class: "<grammar-activation>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("{} parse activation", activation.grammar_slug),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammars,
            Aff::ShowActivations,
            Aff::ShowGrammarStack,
            Aff::ShowParseTrace,
            Aff::ShowParserShadow,
        ]),
        execution: None,
        inspection: format!(
            "id={} environment={} grammar={} span={}..{} root-rule={} reason=\"{}\"",
            activation.id,
            activation.environment,
            activation.grammar,
            activation.span.start,
            activation.span.end,
            activation.root_rule,
            activation.reason
        ),
    }));
}

pub(super) fn project_staged_parse_region(
    sink: &mut dyn EnvironmentObjectSink,
    region: &grammar_frontend::StagedParseRegion,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::staged_parse_region_object_id(region),
        kind: EnvironmentKind::StagedRegion,
        meta_class: "<staged-region>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("{} staged region {}", region.adapter, region.object_slug),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarStack,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "adapter={} activation={} grammar={} driver={} oracle={} directive={}..{} span={}..{} forms={} materialized={:?} data={}",
            region.adapter,
            region.activation,
            region.grammar,
            region.driver.as_str(),
            region.oracle.as_str(),
            region.activation_directive.start,
            region.activation_directive.end,
            region.source_span.start,
            region.source_span.end,
            region.forms_data,
            region.materialized_source,
            region.data
        ),
    }));
}

pub(super) fn project_grammar_extension_activation(
    sink: &mut dyn EnvironmentObjectSink,
    activation: &grammar_frontend::GrammarExtensionActivation,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::grammar_extension_activation_object_id(activation),
        kind: EnvironmentKind::GrammarExtensionActivation,
        meta_class: "<grammar-extension-activation>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("{} extension activation {}", activation.adapter, activation.object_slug),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarExtension,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "adapter={} activation={} grammar={} directive={}..{} marker={}..{} end={}..{} span={}..{} capabilities=[{}] emitted-forms={}",
            activation.adapter,
            activation.activation,
            activation.grammar,
            activation.activation_directive.start,
            activation.activation_directive.end,
            activation.start_marker.start,
            activation.start_marker.end,
            activation.end_marker.start,
            activation.end_marker.end,
            activation.source_span.start,
            activation.source_span.end,
            render_extension_capabilities(&activation.capabilities),
            activation.emitted_form_count
        ),
    }));
}

pub(super) fn project_grammar_extension_emission(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
    emission: &grammar_frontend::GrammarExtensionEmission,
) {
    use EnvironmentAffordance as Aff;

    let generated = frontend_emission_generated_label(artifacts, emission)
        .unwrap_or_else(|| "none".to_string());
    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::grammar_extension_emission_object_id(emission),
        kind: EnvironmentKind::GrammarExtensionEmission,
        meta_class: "<grammar-extension-emission>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!(
            "{} {} f{}",
            emission.adapter, emission.form_kind, emission.form_index
        ),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarExtension,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "adapter={} activation={} form-index={} kind={} span={}..{} generated={} data={}",
            emission.adapter,
            emission.activation,
            emission.form_index,
            emission.form_kind,
            emission.source_span.start,
            emission.source_span.end,
            generated,
            emission.data
        ),
    }));
}

pub(super) fn project_grammar_extension_provenance(
    sink: &mut dyn EnvironmentObjectSink,
    provenance: &grammar_frontend::GrammarExtensionProvenance,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: grammar_frontend::grammar_extension_provenance_object_id(provenance),
        kind: EnvironmentKind::GrammarExtensionProvenance,
        meta_class: "<grammar-extension-provenance>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("{} provenance {}", provenance.adapter, provenance.rule_name),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowGrammarExtension,
            Aff::ShowParseTrace,
        ]),
        execution: None,
        inspection: format!(
            "adapter={} activation={} grammar={} rule={} rule-name={} nodes={}",
            provenance.adapter,
            provenance.activation,
            provenance.grammar,
            provenance.rule,
            provenance.rule_name,
            provenance.node_count
        ),
    }));
}

pub(super) fn project_environment_class(
    module: &sem::Module,
    runtime: &RuntimeLayout,
    sink: &mut dyn EnvironmentObjectSink,
    class: &sem::Class,
) {
    use EnvironmentAffordance as Aff;

    let runtime_class = runtime.class(class.id);
    let runtime_kind =
        runtime_class.map_or("missing", |class| runtime_object_kind_label(class.kind));
    let superclass = sem_superclass_label(module, class.superclass);
    let superclass_chain = sem_superclass_chain_label(module, class.id);
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("class:c{}", class.id.0),
        kind: EnvironmentKind::Class,
        meta_class: "<class>",
        origin: eop_class_origin(class.origin),
        storage: eop_class_storage(class.origin),
        title: class.name.clone(),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpMop,
            Aff::DumpEop,
            Aff::ShowRuntimeLayout,
            Aff::ShowSlots,
        ]),
        execution: None,
        inspection: format!(
            "definition={} class-id=c{} superclass={superclass} chain={superclass_chain} finalized={} direct-slots={} effective-slots={} init-plan={} accepted-keywords={} initialize-methods=deferred override=explicit-init-args-over-defaults runtime={runtime_kind} {}",
            class.definition,
            class.id.0,
            class.finalized,
            class.direct_slots.len(),
            class.effective_slots.len(),
            sem_initialization_plan_summary(module, class),
            sem_initialization_keywords(class),
            sem_class_sealing_label(class)
        ),
    }));

    for slot in &class.effective_slots {
        project_environment_slot(module, sink, class, slot);
        project_environment_accessor(module, sink, class, slot);
    }
}

pub(super) fn project_environment_slot(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    class: &sem::Class,
    slot: &sem::EffectiveSlot,
) {
    use EnvironmentAffordance as Aff;

    let source = if slot.source_class == class.id {
        "direct"
    } else {
        "inherited"
    };
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("slot:c{}.s{}", class.id.0, slot.id.0),
        kind: EnvironmentKind::Slot,
        meta_class: "<slot>",
        origin: eop_slot_origin(module, slot),
        storage: eop_slot_storage(module, slot),
        title: format!("{}.{}", class.name, slot.name),
        affordances: Vec::from([Aff::Inspect, Aff::DumpMop, Aff::DumpEop, Aff::ShowAccessor]),
        execution: None,
        inspection: format!(
            "definition={} owner=class:c{} slot-id=s{} source={} source-slot=class:c{}.s{} kind={} type={} init-keyword={}:{} init-value={} allocation={} mutability={} runtime={}",
            slot.definition,
            class.id.0,
            slot.id.0,
            source,
            slot.source_class.0,
            slot.source_slot.0,
            sem_kind_label(module, slot.kind),
            slot.type_name,
            slot.init_keyword,
            if slot.required_init_keyword {
                " required"
            } else {
                ""
            },
            sem_effective_slot_init_value_label(slot),
            sem_slot_allocation_label(slot.allocation),
            sem_slot_mutability_label(slot.mutability),
            sem_runtime_repr(slot.kind)
        ),
    }));
}

pub(super) fn project_environment_accessor(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    class: &sem::Class,
    slot: &sem::EffectiveSlot,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("accessor:c{}.s{}", class.id.0, slot.id.0),
        kind: EnvironmentKind::Accessor,
        meta_class: "<accessor>",
        origin: eop_slot_origin(module, slot),
        storage: eop_slot_storage(module, slot),
        title: slot.accessor.name.clone(),
        affordances: Vec::from([Aff::Inspect, Aff::DumpMop, Aff::DumpEop, Aff::ShowSlot]),
        execution: Some(format!(
            "callable=known result={} reads=slot:c{}.s{}",
            sem_kind_label(module, slot.accessor.result_kind),
            class.id.0,
            slot.id.0
        )),
        inspection: format!(
            "definition={} owner=class:c{} slot=s{} source-slot=class:c{}.s{}",
            slot.accessor.definition,
            class.id.0,
            slot.id.0,
            slot.source_class.0,
            slot.source_slot.0
        ),
    }));
}

pub(super) fn project_environment_generic(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    generic: &sem::GenericFunction,
) {
    use EnvironmentAffordance as Aff;

    let params = generic
        .params
        .iter()
        .zip(&generic.param_kinds)
        .map(|(name, kind)| match kind {
            Some(kind) => format!("{name}:{}", sem_kind_label(module, *kind)),
            None => format!("{name}:untyped"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let method_count = module
        .methods
        .iter()
        .filter(|method| method.generic == generic.id)
        .count();
    let dispatch = dispatch_methods(module, generic.id)
        .iter()
        .map(|method| {
            format!(
                "m{}=>{}",
                method.id.0,
                sem_dispatch_applicability_vector_label(module, &method.specializers)
            )
        })
        .collect::<Vec<_>>()
        .join(";");
    let generated = !matches!(generic.origin, sem::GenericFunctionOrigin::Source);
    let mut affordances = Vec::from([Aff::Inspect, Aff::DumpMop, Aff::DumpEop, Aff::ShowDispatch]);
    // A sealed generic takes no method from outside its source.
    if !generated && !generic.sealing.is_sealed() {
        affordances.push(Aff::AddMethod);
    }
    if !generated {
        affordances.push(Aff::PreviewStrict);
    }
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("generic:g{}", generic.id.0),
        kind: EnvironmentKind::Generic,
        meta_class: "<generic-function>",
        origin: if generated {
            EnvironmentOrigin::CompilerGenerated
        } else {
            EnvironmentOrigin::SourceAuthored
        },
        storage: if generated {
            EnvironmentStorage::CachedArtifact
        } else {
            EnvironmentStorage::SourceDefined
        },
        title: format!(
            "{}({params}) -> {}",
            generic.name,
            sem_kind_list_label(module, &generic.result_kinds)
        ),
        affordances,
        execution: Some(format!(
            "callable=generic arity={} dispatch-params={} methods={method_count}",
            generic.arity,
            dispatch_params_label(&generic.dispatch_params)
        )),
        inspection: format!(
            "definition={} generic-id=g{} origin={} dispatch={dispatch} sealing={}{}",
            generic.definition,
            generic.id.0,
            sem_generic_origin_label(generic.origin),
            generic.sealing.as_str(),
            strict_label(generic.strict)
        ),
    }));
}

pub(super) fn project_environment_method(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    method: &sem::Method,
) {
    use EnvironmentAffordance as Aff;

    let generic = module.generics.get(method.generic.0 as usize);
    let generic_name = generic.map_or("<?>", |generic| generic.name.as_str());
    let specializers = sem_specializer_vector_label(module, &method.specializers);
    let specializer_origins = sem_specializer_origin_vector_label(module, &method.specializers);
    let applicable = sem_dispatch_applicability_vector_label(module, &method.specializers);
    let generated = matches!(method.origin, sem::MethodOrigin::SlotSetter { .. });
    let mut affordances = Vec::from([
        Aff::Inspect,
        Aff::DumpSem,
        Aff::DumpLowered,
        Aff::DumpTape,
        Aff::DumpEop,
        Aff::ShowDependencies,
        Aff::ShowTypes,
    ]);
    if !generated {
        affordances.extend([Aff::EditBody, Aff::PreviewStrict, Aff::ShowClaims]);
    }
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("method:m{}", method.id.0),
        kind: EnvironmentKind::Method,
        meta_class: "<method>",
        origin: if generated {
            EnvironmentOrigin::CompilerGenerated
        } else {
            EnvironmentOrigin::SourceAuthored
        },
        storage: if generated {
            EnvironmentStorage::CachedArtifact
        } else {
            EnvironmentStorage::SourceDefined
        },
        title: format!(
            "{generic_name}{specializers} -> {}",
            sem_kind_list_label(module, &method.result_kinds)
        ),
        affordances,
        execution: Some(format!(
            "callable=method participates-in=generic:g{} specializers={specializers}",
            method.generic.0
        )),
        inspection: format!(
            "definition={} method-id=m{} method-origin={} specializer-origins={specializer_origins} applies-to={applicable}{}",
            method.definition,
            method.id.0,
            sem_method_origin_label(method.origin),
            strict_label(method.strict)
        ),
    }));
}

pub(super) fn project_environment_function(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    function: &sem::Function,
) {
    use EnvironmentAffordance as Aff;

    let params = function
        .params
        .iter()
        .zip(&function.param_kinds)
        .map(|(local, kind)| {
            let name = function
                .locals
                .get(local.0 as usize)
                .map_or("?", |local| local.name.as_str());
            format!("{name}:{}", sem_kind_label(module, *kind))
        })
        .collect::<Vec<_>>()
        .join(", ");
    // A kernel function, the value a built-in is, has no source to edit
    // and is no entry point.
    let (origin, storage, affordances) = if function.kernel {
        (
            EnvironmentOrigin::CompilerGenerated,
            EnvironmentStorage::CachedArtifact,
            Vec::from([
                Aff::Inspect,
                Aff::DumpSem,
                Aff::DumpLowered,
                Aff::DumpTape,
                Aff::DumpEop,
                Aff::ShowDependencies,
                Aff::ShowTypes,
            ]),
        )
    } else {
        (
            EnvironmentOrigin::SourceAuthored,
            EnvironmentStorage::SourceDefined,
            Vec::from([
                Aff::Inspect,
                Aff::DumpSem,
                Aff::DumpLowered,
                Aff::DumpTape,
                Aff::DumpEop,
                Aff::Run,
                Aff::ShowDependencies,
                Aff::ShowTypes,
                Aff::EditBody,
                Aff::PreviewStrict,
                Aff::ShowClaims,
            ]),
        )
    };
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("function:f{}", function.id.0),
        kind: EnvironmentKind::Function,
        meta_class: "<function>",
        origin,
        storage,
        title: format!(
            "{}({params}) -> {}",
            function.name,
            sem_kind_list_label(module, &function.result_kinds)
        ),
        affordances,
        execution: Some(format!("callable=direct arity={}", function.params.len())),
        inspection: format!(
            "definition={} function-id=f{}{}",
            function.definition,
            function.id.0,
            strict_label(function.strict)
        ),
    }));
}

pub(super) fn project_environment_host_function(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    function: &sem::ResolvedHostFunction,
) {
    use EnvironmentAffordance as Aff;

    let params = sem_kind_list_label(module, &function.param_kinds);
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("host-function:{}", function.name),
        kind: EnvironmentKind::HostFunction,
        meta_class: "<host-function>",
        origin: EnvironmentOrigin::HostBacked,
        storage: EnvironmentStorage::HostRegistry,
        title: format!(
            "{}({params}) -> {}",
            function.name,
            sem_kind_label(module, function.result_kind)
        ),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpSem,
            Aff::DumpLowered,
            Aff::DumpTape,
            Aff::DumpEop,
        ]),
        execution: Some(format!(
            "callable=host scalar=true arity={}",
            function.param_kinds.len()
        )),
        inspection: format!("host-function-id=h{} handler=embedding", function.id.0),
    }));
}

pub(super) fn project_environment_constant(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    constant: &sem::Constant,
) {
    use EnvironmentAffordance as Aff;

    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("constant:k{}", constant.id.0),
        kind: EnvironmentKind::Constant,
        meta_class: "<constant>",
        origin: EnvironmentOrigin::SourceAuthored,
        storage: EnvironmentStorage::SourceDefined,
        title: format!(
            "{} = {}",
            constant.name,
            sem_kind_label(module, constant.result_kind)
        ),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::DumpSem,
            Aff::DumpLowered,
            Aff::DumpTape,
            Aff::DumpEop,
            Aff::ShowDependencies,
            Aff::ShowTypes,
            Aff::PreviewStrict,
            Aff::ShowClaims,
        ]),
        execution: Some("binding=immutable top-level".to_string()),
        inspection: format!(
            "definition={} constant-id=k{}{}",
            constant.definition,
            constant.id.0,
            strict_label(constant.strict)
        ),
    }));
}

pub(super) fn project_environment_dispatch_site(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    site: &DispatchSiteRecord,
) {
    use EnvironmentAffordance as Aff;

    let generic = generic_label(module, site.generic);
    let static_kinds = sem_kind_vector_label(module, &site.static_argument_kinds);
    let exact_classes = exact_class_vector_label(module, &site.exact_static_classes);
    let selected = site.selected_method.map_or_else(
        || "runtime-needed".into(),
        |method| method_label(module, method),
    );
    let artifact_keys = site
        .related_artifacts
        .iter()
        .map(|report| report.key.to_string())
        .collect::<Vec<_>>()
        .join(",");
    sink.emit(environment_object(EnvironmentObjectParts {
        id: site.id.clone(),
        kind: EnvironmentKind::DispatchSite,
        meta_class: "<dispatch-site>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("{generic} in {}", site.owner.name),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::ShowDispatch,
            Aff::ShowDependencies,
            Aff::DumpLowered,
            Aff::DumpTape,
            Aff::DumpEop,
            Aff::OpenSource,
        ]),
        execution: Some(format!(
            "dispatcher={} runtime-needed={} selected={selected} send={}",
            site.lowered_dispatcher,
            site.runtime_needed,
            send_label(site)
        )),
        inspection: format!(
            "key={} owner={} {} site={} span={}..{} generic={} contract={} static-args={} exact-classes={} applicable={} rejected={} artifacts={artifact_keys}",
            site.key,
            site.owner.kind.as_str(),
            site.owner.name,
            site.site,
            site.span.start,
            site.span.end,
            generic,
            generic_contract_label(module, site.generic),
            static_kinds,
            exact_classes,
            site.applicable.len(),
            site.rejected.len()
        ),
    }));
}

/// The fixes that could prove `decision`, each with the annotation
/// mutation that makes it when there is one; see
/// [`SessionArtifacts::strict_fixes`].
pub(crate) fn fix_offers(
    module: &sem::Module,
    typed: &typing::DefinitionTyping,
    decision: &typing::TypingDecision,
    sites: &[AnnotationSite],
) -> Vec<StrictFixOffer> {
    typing::strict_fixes(module, typed, decision)
        .into_iter()
        .map(|fix| {
            let annotation = match &fix {
                typing::StrictFix::Annotate { span, .. } => sites
                    .iter()
                    .find(|site| {
                        site.span == *span
                            && site.target.definition() == decision.owner
                            && matches!(site.target, AnnotationTarget::Binding { .. })
                    })
                    .zip(fix.annotation_source(module))
                    .map(|(site, type_source)| (site.target.clone(), type_source)),
                _ => None,
            };
            StrictFixOffer {
                description: fix.describe(module),
                fix,
                annotation,
            }
        })
        .collect()
}

/// Stable EOP id of one typing decision: owner definition plus check site,
/// such as `typing:def…:s2`.
pub(super) fn typing_decision_object_id(decision: &typing::TypingDecision) -> String {
    typing::decision_id(decision)
}

pub(super) fn typing_policy_label(config: typing::TypingConfig) -> String {
    typing::TypingCheck::ALL
        .iter()
        .map(|check| {
            let policy = config.policy(*check);
            format!(
                "{}=proved:{},checked:{},refuted:{}",
                check.as_str(),
                policy.proved.as_str(),
                policy.checked.as_str(),
                policy.refuted.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn typing_dispatch_site<'a>(
    decision: &typing::TypingDecision,
    sites: &'a [DispatchSiteRecord],
) -> Option<&'a DispatchSiteRecord> {
    if decision.check != typing::TypingCheck::Dispatch {
        return None;
    }
    sites
        .iter()
        .find(|site| site.owner.definition == decision.owner && site.site == decision.site)
}

pub(super) fn project_typing(
    artifacts: &SessionArtifacts,
    dispatch_sites: &[DispatchSiteRecord],
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let typed = &artifacts.typing;
    let mut config = environment_object(EnvironmentObjectParts {
        id: TYPING_CONFIG_OBJECT_ID.into(),
        kind: EnvironmentKind::TypingConfig,
        meta_class: "<typing-config>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("typing {}", typing::config_label(typed.config)),
        affordances: Vec::from([
            Aff::Inspect,
            Aff::ShowTyping,
            Aff::ShowDependencies,
            Aff::DumpEop,
            Aff::SetTypingPolicy,
            Aff::SetCodegenPolicy,
        ]),
        execution: None,
        inspection: format!(
            "config={} codegen={} status={} decisions={} proved={} checked={} refuted={} {}",
            typing::config_label(typed.config),
            artifacts.codegen_policy.as_str(),
            typed.status.as_str(),
            typed.decisions().count(),
            typed.count(typing::TypingVerdict::Proved),
            typed.count(typing::TypingVerdict::Checked),
            typed.count(typing::TypingVerdict::Refuted),
            typing_policy_label(typed.config)
        ),
    });
    config.typing = Some(TypingFacet::Config {
        config: typed.config,
        status: typed.status,
    });
    sink.emit(config);

    for owner_typing in &typed.definitions {
        for decision in &owner_typing.decisions {
            project_typing_decision(artifacts, dispatch_sites, owner_typing, decision, sink);
        }
    }
}

pub(super) fn project_typing_decision(
    artifacts: &SessionArtifacts,
    dispatch_sites: &[DispatchSiteRecord],
    owner_typing: &typing::DefinitionTyping,
    decision: &typing::TypingDecision,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let module = &artifacts.sem;
    let typed = &artifacts.typing;
    let owner = typing::definition_label(module, decision.owner);
    let expected = typing::expectation_label(module, &decision.expected);
    let title = match (&decision.expected, decision.check) {
        (typing::TypingExpectation::Dispatch { generic, .. }, _) => {
            format!("dispatch {} in {owner}", generic_label(module, *generic))
        }
        (_, typing::TypingCheck::Instance) => format!("instance? {expected} in {owner}"),
        (_, typing::TypingCheck::Range) => format!("range {expected} in {owner}"),
        (_, typing::TypingCheck::Overflow) => format!("overflow {expected} in {owner}"),
        (_, typing::TypingCheck::Dispatch | typing::TypingCheck::Cast) => {
            format!("cast to {expected} in {owner}")
        }
    };
    let severity = typed.severity(decision);
    let dispatch_site = typing_dispatch_site(decision, dispatch_sites)
        .map_or_else(|| "none".into(), |site| site.id.clone());
    let depends_on = owner_typing.dependencies(decision);
    let depends_label = if depends_on.is_empty() {
        "none".to_string()
    } else {
        depends_on
            .iter()
            .map(|dependency| artifacts.dependency_object_id(*dependency))
            .collect::<Vec<_>>()
            .join(",")
    };
    let codegen = artifacts.check_codegen(decision);
    let mut object = environment_object(EnvironmentObjectParts {
        id: typing_decision_object_id(decision),
        kind: EnvironmentKind::TypingDecision,
        meta_class: "<typing-decision>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title,
        affordances: Vec::from([Aff::Inspect, Aff::ShowTyping, Aff::OpenSource, Aff::DumpEop]),
        execution: None,
        inspection: format!(
            "check={} verdict={} rule={} owner={} span={}..{} expected={expected} actual={} severity={} dispatch-site={dispatch_site} depends-on={depends_label} codegen={} origin={} strict={}",
            decision.check.as_str(),
            decision.verdict.as_str(),
            decision.rule.as_str(),
            decision.owner,
            decision.span.start,
            decision.span.end,
            typing::type_name_list(module, &decision.actual),
            severity.as_str(),
            codegen.as_str(),
            decision.origin.as_str(),
            typed
                .strict_violation(decision)
                .map_or("none", typing::StrictViolation::as_str),
        ),
    });
    object.typing = Some(TypingFacet::Decision {
        decision: decision.clone(),
        severity,
        reasons: decision
            .because
            .iter()
            .map(|reason| owner_typing.reason_chain(module, *reason))
            .collect(),
        depends_on,
        assumes: decision
            .assumes
            .iter()
            .filter_map(|reason| match owner_typing.reason(*reason)?.kind {
                typing::ReasonKind::ClosedWorld(assumption) => {
                    Some(typing::assumption_label(module, assumption))
                }
                _ => None,
            })
            .collect(),
        codegen,
    });
    sink.emit(object);
}

/// Stable EOP id of a definition's contract object, such as `contract:def…`.
pub(super) fn contract_object_id(definition: DefinitionId) -> String {
    format!("contract:{definition}")
}

/// Projects one contract object per function, generic, and method.
pub(super) fn project_contracts(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let module = &artifacts.sem;
    let mut dependents = alloc::collections::BTreeMap::<DefinitionId, usize>::new();
    let mut assumed = alloc::collections::BTreeMap::<DefinitionId, usize>::new();
    for owner in &artifacts.typing.definitions {
        for decision in &owner.decisions {
            for dependency in owner.dependencies(decision) {
                match dependency {
                    typing::TypingDependency::Contract(definition) => {
                        *dependents.entry(definition).or_default() += 1;
                    }
                    typing::TypingDependency::Methods(generic) => {
                        if let Some(generic) = module.generics.get(generic.0 as usize) {
                            *assumed.entry(generic.definition).or_default() += 1;
                        }
                    }
                    typing::TypingDependency::Sealed(class) => {
                        if let Some(class) = module.classes.get(class.0 as usize) {
                            *dependents.entry(class.definition).or_default() += 1;
                        }
                    }
                    typing::TypingDependency::Class(_) => {}
                }
            }
        }
    }
    project_sealed_class_contracts(artifacts, &dependents, sink);
    let definitions = module
        .functions
        .iter()
        .map(|function| (function.definition, function.span))
        .chain(
            module
                .generics
                .iter()
                .map(|generic| (generic.definition, generic.span)),
        )
        .chain(
            module
                .methods
                .iter()
                .map(|method| (method.definition, method.span)),
        );
    for (definition, span) in definitions {
        let Some(contract) = module.contract(definition) else {
            continue;
        };
        let label = typing::definition_label(module, definition);
        let mut object = environment_object(EnvironmentObjectParts {
            id: contract_object_id(definition),
            kind: EnvironmentKind::Contract,
            meta_class: "<contract>",
            origin: EnvironmentOrigin::CompilerGenerated,
            storage: EnvironmentStorage::CachedArtifact,
            title: format!("contract of {label}"),
            affordances: Vec::from([
                Aff::Inspect,
                Aff::ShowDependents,
                Aff::OpenSource,
                Aff::DumpEop,
            ]),
            execution: None,
            inspection: format!(
                "definition={definition} params={} results={} dependents={}{}",
                value_contract_list_label(module, &contract.params),
                value_contract_list_label(module, &contract.results),
                dependents.get(&definition).copied().unwrap_or(0),
                generic_closed_world_label(module, definition, &assumed)
            ),
        });
        object.source = SourceFacet::new(Some(artifacts.source.id), Some(definition), Some(span));
        object.artifacts = artifact_facet(
            artifacts.source.id,
            &[QueryArtifact::Bind, QueryArtifact::Typing],
        );
        object.typing = Some(TypingFacet::Contract {
            definition,
            contract,
        });
        sink.emit(object);
    }
}

/// Projects one claims object per source function, method, and constant:
/// its claim report in brief, with `show-claims` rendering the whole
/// report.
pub(super) fn project_claims(artifacts: &SessionArtifacts, sink: &mut dyn EnvironmentObjectSink) {
    use EnvironmentAffordance as Aff;

    let module = &artifacts.sem;
    let definitions = module
        .functions
        .iter()
        .map(|function| (function.definition, function.span))
        .chain(
            module
                .methods
                .iter()
                .filter(|method| {
                    matches!(
                        method.origin,
                        sem::MethodOrigin::Source | sem::MethodOrigin::Session { .. }
                    )
                })
                .map(|method| (method.definition, method.span)),
        )
        .chain(
            module
                .constants
                .iter()
                .map(|constant| (constant.definition, constant.span)),
        )
        .chain(
            module
                .classes
                .iter()
                .flat_map(|class| &class.direct_slots)
                .filter(|slot| slot.initializer.is_some())
                .map(|slot| (slot.definition, slot.span)),
        );
    let sites = artifacts.annotation_sites();
    let inputs = artifacts.claim_inputs(&sites);
    for (definition, span) in definitions {
        let Some(report) =
            crate::claims::build(&inputs, definition, crate::claims::ClaimDetail::Summary)
        else {
            continue;
        };
        let tally = report.tally;
        let mut object = environment_object(EnvironmentObjectParts {
            id: report.object.clone(),
            kind: EnvironmentKind::Claims,
            meta_class: "<claims>",
            origin: EnvironmentOrigin::CompilerGenerated,
            storage: EnvironmentStorage::CachedArtifact,
            title: format!("claims of {}", report.label),
            affordances: Vec::from([Aff::Inspect, Aff::ShowClaims, Aff::OpenSource, Aff::DumpEop]),
            execution: None,
            inspection: format!(
                "definition={definition} typing={} codegen={} strict={} sites={} proved={} relied={} runtime={} checked={} refuted={} errors={} strict-unmet={} support={}",
                report.typing.as_str(),
                report.codegen.as_str(),
                report
                    .strict
                    .source
                    .map_or("none", typing::StrictSource::as_str),
                tally.sites,
                tally.proved,
                tally.relied,
                tally.runtime,
                tally.checked,
                tally.refuted,
                tally.errors,
                report.strict.unmet,
                report.support.len()
            ),
        });
        object.source = SourceFacet::new(Some(artifacts.source.id), Some(definition), Some(span));
        object.artifacts = artifact_facet(
            artifacts.source.id,
            &[
                QueryArtifact::DefinitionTyping(definition),
                QueryArtifact::Typing,
                QueryArtifact::LoweredModule,
            ],
        );
        object.typing = Some(TypingFacet::Claims {
            definition,
            tally,
            strict_unmet: report.strict.unmet,
        });
        sink.emit(object);
    }
}

/// For a generic's contract object, ` sealing=<open|sealed> methods=N
/// assumed-by=M`: whether its method set is sealed, how many methods it has,
/// and how many decisions rely on that set. Empty for other definitions.
pub(super) fn generic_closed_world_label(
    module: &sem::Module,
    definition: DefinitionId,
    assumed: &alloc::collections::BTreeMap<DefinitionId, usize>,
) -> String {
    let Some(generic) = module
        .generics
        .iter()
        .find(|generic| generic.definition == definition)
    else {
        return String::new();
    };
    format!(
        " sealing={} methods={} assumed-by={}",
        generic.sealing.as_str(),
        module
            .methods
            .iter()
            .filter(|method| method.generic == generic.id)
            .count(),
        assumed.get(&definition).copied().unwrap_or(0)
    )
}

/// Projects a contract object for each sealed class: the closed world its
/// sealing promises, with `show-dependents` listing the decisions relying
/// on it.
pub(super) fn project_sealed_class_contracts(
    artifacts: &SessionArtifacts,
    dependents: &alloc::collections::BTreeMap<DefinitionId, usize>,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let module = &artifacts.sem;
    for class in module
        .classes
        .iter()
        .filter(|class| class.sealing.is_sealed())
    {
        let Some(assumption) = typing::closed_world(module, typing::Assumption::Sealed(class.id))
        else {
            continue;
        };
        let subclasses = module
            .direct_subclasses(class.id)
            .into_iter()
            .map(|subclass| module.classes[subclass.0 as usize].name.clone())
            .collect::<Vec<_>>()
            .join(",");
        let mut object = environment_object(EnvironmentObjectParts {
            id: contract_object_id(class.definition),
            kind: EnvironmentKind::Contract,
            meta_class: "<contract>",
            origin: EnvironmentOrigin::CompilerGenerated,
            storage: EnvironmentStorage::CachedArtifact,
            title: format!("contract of sealed class {}", class.name),
            affordances: Vec::from([
                Aff::Inspect,
                Aff::ShowDependents,
                Aff::OpenSource,
                Aff::DumpEop,
            ]),
            execution: None,
            inspection: format!(
                "definition={} class=class:c{} sealing=sealed abstract={} subclasses=[{subclasses}] dependents={}",
                class.definition,
                class.id.0,
                if class.is_abstract { "yes" } else { "no" },
                dependents.get(&class.definition).copied().unwrap_or(0)
            ),
        });
        object.source = SourceFacet::new(
            Some(artifacts.source.id),
            Some(class.definition),
            Some(class.span),
        );
        object.artifacts = artifact_facet(
            artifacts.source.id,
            &[QueryArtifact::Bind, QueryArtifact::Typing],
        );
        object.typing = Some(TypingFacet::SealedClass {
            class: class.id,
            assumption,
        });
        sink.emit(object);
    }
}

/// The label a types dump appends to a binding's or result's line: its
/// annotation target id and whether its type is written or inferred.
pub(super) fn annotation_label(
    sites: &[AnnotationSite],
    anchor: typing::TypesAnchor,
) -> Option<String> {
    let site = sites.iter().find(|site| match (anchor, &site.target) {
        (typing::TypesAnchor::Binding(span), AnnotationTarget::Binding { .. }) => site.span == span,
        (typing::TypesAnchor::Result(definition), AnnotationTarget::Result { definition: at }) => {
            *at == definition
        }
        _ => false,
    })?;
    Some(format!(
        "annotation={} id={}",
        site.declaration().as_str(),
        site.target
    ))
}

/// Renders one binding's type report for `show-types` on a binding object.
pub(super) fn render_binding_type(
    module: &sem::Module,
    site: &AnnotationSite,
    report: &typing::TypeReport,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "binding {} {}", site.target, site.role.as_str());
    let _ = writeln!(
        out,
        "type: {} at {}..{}",
        typing::type_name(module, &report.ty),
        report.span.start,
        report.span.end
    );
    let _ = writeln!(
        out,
        "declared: {} {}",
        typing::type_name(module, &report.declared),
        report
            .declaration
            .unwrap_or_else(|| site.declaration())
            .as_str()
    );
    if let Some((text, _)) = &site.written {
        let _ = writeln!(out, "annotation: {text}");
    }
    let _ = writeln!(out, "because: {}", report.reason_chain(module));
    for read in &report.uses {
        let _ = writeln!(
            out,
            "use @{}..{} {} because={}",
            read.span.start,
            read.span.end,
            typing::type_name(module, &read.ty),
            report.chain(module, read.reason)
        );
    }
    out
}

/// Projects one object per annotation target: `binding:<definition>:<name>`
/// for parameters and `let` bindings, `result:<definition>` for results and
/// constant values.
pub(super) fn project_annotation_sites(
    artifacts: &SessionArtifacts,
    sink: &mut dyn EnvironmentObjectSink,
) {
    use EnvironmentAffordance as Aff;

    let module = &artifacts.sem;
    for site in artifacts.annotation_sites() {
        let definition = site.target.definition();
        let owner = typing::definition_label(module, definition);
        let (kind, meta_class, title) = match &site.target {
            AnnotationTarget::Binding { name, .. } => (
                EnvironmentKind::Binding,
                "<binding>",
                format!("{} {name} of {owner}", site.role.as_str()),
            ),
            AnnotationTarget::Result { .. } => (
                EnvironmentKind::DefinitionResult,
                "<result>",
                format!("result of {owner}"),
            ),
        };
        let annotation = site.written.as_ref().map(|(text, _)| text.clone());
        let mut object = environment_object(EnvironmentObjectParts {
            id: site.target.to_string(),
            kind,
            meta_class,
            origin: EnvironmentOrigin::SourceAuthored,
            storage: EnvironmentStorage::SourceDefined,
            title,
            affordances: Vec::from([
                Aff::Inspect,
                Aff::ShowTypes,
                Aff::Annotate,
                Aff::PreviewAnnotation,
                Aff::OpenSource,
                Aff::DumpEop,
            ]),
            execution: None,
            inspection: format!(
                "definition={definition} role={} declared={} annotation={} span={}..{}",
                site.role.as_str(),
                site.declaration().as_str(),
                annotation.as_deref().unwrap_or("none"),
                site.span.start,
                site.span.end
            ),
        });
        object.source =
            SourceFacet::new(Some(artifacts.source.id), Some(definition), Some(site.span));
        object.artifacts = artifact_facet(
            artifacts.source.id,
            &[
                QueryArtifact::Ast,
                QueryArtifact::DefinitionTyping(definition),
            ],
        );
        object.typing = Some(TypingFacet::Annotation {
            declaration: site.declaration(),
            target: site.target,
            role: site.role,
            annotation,
        });
        sink.emit(object);
    }
}

/// Renders contract values as `(<integer>, callable(<integer>) => <circle>)`.
pub(super) fn value_contract_list_label(
    module: &sem::Module,
    values: &[interloko_model::contract::ValueContract],
) -> String {
    let values = values
        .iter()
        .map(|value| format!("{}", value.display(module)))
        .collect::<Vec<_>>()
        .join(", ");
    format!("({values})")
}

/// The EOP object a typing dependency refers to, as described by
/// [`SessionArtifacts::dependency_object_id`].
pub(crate) fn typing_dependency_object_id(
    module: &sem::Module,
    dependency: typing::TypingDependency,
) -> String {
    match dependency {
        typing::TypingDependency::Contract(definition) => {
            if module.contract(definition).is_some() {
                return contract_object_id(definition);
            }
            if let Some(constant) = module
                .constants
                .iter()
                .find(|constant| constant.definition == definition)
            {
                return format!("constant:k{}", constant.id.0);
            }
            module
                .classes
                .iter()
                .find_map(|class| {
                    class
                        .direct_slots
                        .iter()
                        .find(|slot| slot.definition == definition)
                        .map(|slot| format!("accessor:c{}.s{}", class.id.0, slot.id.0))
                })
                .unwrap_or_else(|| format!("definition:{definition}"))
        }
        typing::TypingDependency::Methods(generic) => format!("generic:g{}", generic.0),
        typing::TypingDependency::Class(class) => format!("class:c{}", class.0),
        // A sealed class's closed world is its contract.
        typing::TypingDependency::Sealed(class) => {
            module.classes.get(class.0 as usize).map_or_else(
                || format!("class:c{}", class.0),
                |class| contract_object_id(class.definition),
            )
        }
    }
}

pub(super) fn explain_typing_decision(
    artifacts: &SessionArtifacts,
    decision: &typing::TypingDecision,
) -> String {
    let module = &artifacts.sem;
    let typed = &artifacts.typing;
    let policy = typed.config.policy(decision.check);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "typing decision {}",
        typing_decision_object_id(decision)
    );
    let _ = writeln!(
        out,
        "owner: {} {}",
        typing::definition_label(module, decision.owner),
        decision.owner
    );
    let _ = writeln!(out, "check: {}", decision.check.as_str());
    let _ = writeln!(out, "origin: {}", decision.origin.as_str());
    let _ = writeln!(out, "verdict: {}", decision.verdict.as_str());
    let _ = writeln!(out, "rule: {}", decision.rule.as_str());
    let _ = writeln!(out, "span: {}..{}", decision.span.start, decision.span.end);
    let _ = writeln!(
        out,
        "expected: {}",
        typing::expectation_label(module, &decision.expected)
    );
    let _ = writeln!(
        out,
        "actual: {}",
        typing::type_name_list(module, &decision.actual)
    );
    if let typing::TypingExpectation::Dispatch { methods, .. } = &decision.expected {
        for method in methods {
            let _ = writeln!(out, "  method {}", method_label(module, *method));
        }
        let _ = writeln!(
            out,
            "selected-method: {}",
            decision
                .selected_method
                .map_or_else(|| "runtime".into(), |method| method_label(module, method))
        );
        if let Some(site) = typing_dispatch_site(decision, &artifacts.dispatch_sites()) {
            let _ = writeln!(out, "dispatch-site: {}", site.id);
        }
    }
    if let Some(owner) = typed.definition(decision.owner) {
        for (index, reason) in decision.because.iter().enumerate() {
            let _ = writeln!(
                out,
                "because #{index}: {}",
                owner.reason_chain(module, *reason)
            );
        }
        for reason in &decision.assumes {
            let _ = writeln!(out, "assumes: {}", owner.reason_chain(module, *reason));
        }
        for dependency in owner.dependencies(decision) {
            let _ = writeln!(
                out,
                "depends-on: {}",
                artifacts.dependency_object_id(dependency)
            );
        }
    }
    let _ = writeln!(
        out,
        "codegen: {} (policy {})",
        artifacts.check_codegen(decision).as_str(),
        artifacts.codegen_policy.as_str()
    );
    let _ = writeln!(
        out,
        "severity: {} (config {} {} proved={} checked={} refuted={})",
        typed.severity(decision).as_str(),
        typing::config_label(typed.config),
        decision.check.as_str(),
        policy.proved.as_str(),
        policy.checked.as_str(),
        policy.refuted.as_str()
    );
    match typed.strictness(decision.owner) {
        Some(source) => {
            let _ = writeln!(
                out,
                "strict: {} ({}; {})",
                typed
                    .strict_violation(decision)
                    .map_or("ok", typing::StrictViolation::as_str),
                source.describe(module),
                if typed.config.strict.requires(decision) {
                    "must be proved"
                } else {
                    "need not be proved"
                }
            );
            for offer in artifacts.strict_fixes(decision) {
                let _ = write!(out, "fix: {}", offer.description);
                if let Some((target, type_source)) = &offer.annotation {
                    let _ = write!(out, " (annotate {target} {type_source})");
                }
                out.push('\n');
            }
        }
        None => {
            let _ = writeln!(out, "strict: none");
        }
    }
    let contract = match artifacts.check_codegen(decision) {
        CheckCodegen::Kept => "contract: advisory; the runtime still performs this check",
        CheckCodegen::Linked => {
            "contract: relied on; the send calls the selected method through a link, which the \
             runtime repoints at the newest code's selection whenever a run installs a unit"
        }
        CheckCodegen::Guarded => {
            "contract: advisory; the send is guarded (observed): it calls the method the runtime \
             last selected for the same argument classes, and asks the runtime when they differ"
        }
        _ => "contract: relied on; the generated code acts on this decision instead of checking",
    };
    let _ = writeln!(out, "{contract}");
    out
}

pub(super) fn project_environment_mutation(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    entry: &AppliedMutation,
) {
    use EnvironmentAffordance as Aff;

    let (request_label, target_label) = match &entry.request {
        SessionMutation::AddMethod { generic, .. } => {
            ("add-method", generic_label(module, *generic))
        }
        SessionMutation::Annotate { target, .. } => ("annotate", target.to_string()),
    };
    let effect_label = match &entry.outcome.effect {
        MutationEffect::InsertedMethod(method) => {
            format!("inserted={}", method_label(module, *method))
        }
        MutationEffect::Annotated(outcome) => format!(
            "annotation={} previous={} changed-decisions={}",
            outcome.edit.text.trim_start_matches([' ', ':', '=', '>']),
            outcome.previous.as_deref().unwrap_or("none"),
            outcome.delta.changes.len()
        ),
    };
    let strategy_label = match entry.outcome.recompute_strategy {
        RecomputeStrategy::FullCandidateRebuild => "full-candidate-rebuild",
    };
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("mutation:m{}", entry.mutation_id),
        kind: EnvironmentKind::Mutation,
        meta_class: "<mutation>",
        origin: EnvironmentOrigin::Session,
        storage: EnvironmentStorage::TransientInMemory,
        title: format!("{request_label} on {target_label} (#{})", entry.mutation_id),
        affordances: Vec::from([Aff::Inspect, Aff::DumpEop]),
        execution: None,
        inspection: format!(
            "mutation-id={} request={request_label} target={target_label} {effect_label} affected-artifacts={} strategy={strategy_label}",
            entry.mutation_id,
            entry.outcome.affected_artifacts.len(),
        ),
    }));
}

pub(super) fn project_environment_runtime_class(
    module: &sem::Module,
    sink: &mut dyn EnvironmentObjectSink,
    index: usize,
    class: &runtime::RuntimeClass,
) {
    use EnvironmentAffordance as Aff;

    let superclass = sem_superclass_label(module, class.superclass);
    sink.emit(environment_object(EnvironmentObjectParts {
        id: format!("runtime-class:c{index}"),
        kind: EnvironmentKind::RuntimeLayoutRow,
        meta_class: "<runtime-class>",
        origin: EnvironmentOrigin::CompilerGenerated,
        storage: EnvironmentStorage::CachedArtifact,
        title: format!("runtime {}", class.name),
        affordances: Vec::from([Aff::Inspect, Aff::DumpMop, Aff::DumpEop, Aff::DumpTape]),
        execution: None,
        inspection: format!(
            "class-id=c{index} storage-kind={} superclass={superclass} slots={}",
            runtime_object_kind_label(class.kind),
            class.slots.len()
        ),
    }));
    for (slot_index, slot) in class.slots.iter().enumerate() {
        let capability = slot.capability();
        let source = module
            .classes
            .get(index)
            .and_then(|sem_class| {
                sem_class
                    .effective_slots
                    .get(slot_index)
                    .map(|effective| sem_effective_slot_source_label(sem_class, effective))
            })
            .unwrap_or_else(|| "source=missing".into());
        sink.emit(environment_object(EnvironmentObjectParts {
            id: format!("runtime-slot:c{index}.s{slot_index}"),
            kind: EnvironmentKind::RuntimeLayoutRow,
            meta_class: "<runtime-slot>",
            origin: EnvironmentOrigin::CompilerGenerated,
            storage: EnvironmentStorage::CachedArtifact,
            title: format!("runtime {}.{}", class.name, slot.name),
            affordances: Vec::from([Aff::Inspect, Aff::DumpMop, Aff::DumpEop, Aff::DumpTape]),
            execution: None,
            inspection: format!(
                "class-id=c{index} slot-id=s{slot_index} storage={} readable={} writable={} write-rejection={} kind={} {source} runtime={}",
                runtime_slot_storage_label(capability.storage),
                capability.readable,
                capability.writable,
                runtime_slot_write_rejection_label(capability.write_rejection),
                runtime_kind_label(module, slot.kind),
                runtime_repr(slot.kind)
            ),
        }));
    }
}

pub(super) fn eop_class_origin(origin: sem::ClassOrigin) -> EnvironmentOrigin {
    match origin {
        sem::ClassOrigin::ObjectRoot => EnvironmentOrigin::CompilerGenerated,
        sem::ClassOrigin::Native => EnvironmentOrigin::SourceAuthored,
        sem::ClassOrigin::BuiltinValue { .. } | sem::ClassOrigin::Condition { .. } => {
            EnvironmentOrigin::CompilerGenerated
        }
        sem::ClassOrigin::HostBacked { .. } => EnvironmentOrigin::HostBacked,
    }
}

pub(super) fn eop_class_storage(origin: sem::ClassOrigin) -> EnvironmentStorage {
    match origin {
        sem::ClassOrigin::ObjectRoot => EnvironmentStorage::CachedArtifact,
        sem::ClassOrigin::Native => EnvironmentStorage::SourceDefined,
        sem::ClassOrigin::BuiltinValue { .. } | sem::ClassOrigin::Condition { .. } => {
            EnvironmentStorage::CachedArtifact
        }
        sem::ClassOrigin::HostBacked { .. } => EnvironmentStorage::HostRegistry,
    }
}

/// Whether `slot` was declared by a kernel condition class.
pub(super) fn kernel_slot(module: &sem::Module, slot: &sem::EffectiveSlot) -> bool {
    module
        .classes
        .get(slot.source_class.0 as usize)
        .is_some_and(|class| matches!(class.origin, sem::ClassOrigin::Condition { .. }))
}

/// A slot's EOP origin. Kernel condition classes declare native slots that
/// no source authored.
pub(super) fn eop_slot_origin(
    module: &sem::Module,
    slot: &sem::EffectiveSlot,
) -> EnvironmentOrigin {
    if kernel_slot(module, slot) {
        return EnvironmentOrigin::CompilerGenerated;
    }
    match slot.origin {
        sem::SlotOrigin::Native => EnvironmentOrigin::SourceAuthored,
        sem::SlotOrigin::HostBacked { .. } => EnvironmentOrigin::HostBacked,
    }
}

pub(super) fn eop_slot_storage(
    module: &sem::Module,
    slot: &sem::EffectiveSlot,
) -> EnvironmentStorage {
    if kernel_slot(module, slot) {
        return EnvironmentStorage::CachedArtifact;
    }
    match slot.origin {
        sem::SlotOrigin::Native => EnvironmentStorage::SourceDefined,
        sem::SlotOrigin::HostBacked { .. } => EnvironmentStorage::HostAdapter,
    }
}

impl SessionArtifacts {
    /// Explains a typing environment object.
    ///
    /// `typing-config:session` renders the policy and every decision; a
    /// `typing:<definition>:s<n>` id renders one decision with its rule,
    /// operand types, the policy that set its severity, and for a strict
    /// owner whether the decision meets strict typing and the fixes that
    /// could make it. A typing finding's `diagnostic:d<n>` id renders the
    /// decision it reports. Function, method, and constant ids render that
    /// definition's decisions.
    #[must_use]
    pub fn explain_typing(&self, id: &str) -> Option<String> {
        if id == TYPING_CONFIG_OBJECT_ID {
            return Some(self.typing.dump(&self.sem));
        }
        if let Some(decision) = self
            .typing
            .decisions()
            .find(|decision| typing_decision_object_id(decision) == id)
            .or_else(|| self.finding_decision(id))
        {
            return Some(explain_typing_decision(self, decision));
        }
        let definition = self
            .environment_objects()
            .into_iter()
            .find(|object| object.id.as_str() == id)
            .filter(|object| {
                matches!(
                    object.kind,
                    EnvironmentKind::Function | EnvironmentKind::Method | EnvironmentKind::Constant
                )
            })?
            .source
            .definition?;
        Some(self.typing.dump_definition(&self.sem, definition))
    }

    /// Returns the typing decision a diagnostic reports, by the diagnostic's
    /// EOP id (`diagnostic:d<n>`); `None` when it names no typing finding.
    #[must_use]
    pub fn finding_decision(&self, diagnostic_id: &str) -> Option<&typing::TypingDecision> {
        let diagnostic = object_index(diagnostic_id, "diagnostic:d")
            .and_then(|index| self.diagnostics.get(index))?;
        let id = diagnostic
            .args
            .iter()
            .find(|arg| arg.name == "decision")?
            .value
            .render();
        self.typing
            .decisions()
            .find(|decision| typing_decision_object_id(decision) == id)
    }

    /// The fixes strict typing suggests for `decision`, each with the
    /// annotation mutation that makes it when there is one. Empty unless
    /// the decision is unproved in a strict definition.
    #[must_use]
    pub fn strict_fixes(&self, decision: &typing::TypingDecision) -> Vec<StrictFixOffer> {
        if self.typing.strict_violation(decision) != Some(typing::StrictViolation::Unproved) {
            return Vec::new();
        }
        let Some(typed) = self.typing.definition(decision.owner) else {
            return Vec::new();
        };
        fix_offers(&self.sem, typed, decision, &self.annotation_sites())
    }

    /// The annotation the `index`th fix (from zero) of the strict error
    /// `diagnostic_id` writes, as [`SessionMutation::Annotate`] and
    /// [`Self::preview_annotation`] take it. This is what the `apply-fix`
    /// and `preview-fix` affordances do.
    ///
    /// Returns `None` when the diagnostic is not a strict error, has no
    /// such fix, or the fix is not one an annotation makes.
    #[must_use]
    pub fn strict_fix_annotation(
        &self,
        diagnostic_id: &str,
        index: usize,
    ) -> Option<(AnnotationTarget, String)> {
        let decision = self.finding_decision(diagnostic_id)?;
        self.strict_fixes(decision)
            .into_iter()
            .nth(index)?
            .annotation
    }

    /// Reports what would fail if the function, method, or constant `id`
    /// names were strict, or each method of a generic, without changing
    /// anything: each would-be error with its decision, reasons, and fixes.
    /// This is the `preview-strict` affordance.
    ///
    /// Returns `None` when `id` names no such definition.
    #[must_use]
    pub fn preview_strict(&self, id: &str) -> Option<String> {
        self.preview_strict_with(id, |message| {
            Ok::<_, core::convert::Infallible>(message.to_string())
        })
        .unwrap_or_else(|error| match error {})
    }

    /// Like [`Self::preview_strict`], rendering each note with the caller's catalog.
    ///
    /// # Errors
    ///
    /// Propagates failures from the supplied note renderer.
    pub fn preview_strict_with<E>(
        &self,
        id: &str,
        mut render_note: impl FnMut(&DiagnosticMessage) -> Result<String, E>,
    ) -> Result<Option<String>, E> {
        let module = &self.sem;
        let definitions = match object_index(id, "generic:g") {
            Some(index) => {
                let Some(generic) = module.generics.get(index) else {
                    return Ok(None);
                };
                module
                    .methods
                    .iter()
                    .filter(|method| method.generic == generic.id)
                    .map(|method| method.definition)
                    .collect()
            }
            None => {
                let Some(definition) = self.definition_object(id) else {
                    return Ok(None);
                };
                alloc::vec![definition]
            }
        };
        let mut out = String::new();
        for definition in definitions {
            let preview = self.typing.strict_preview(module, definition);
            let _ = writeln!(
                out,
                "strict preview {} (not applied) strict={} errors={}",
                typing::definition_label(module, definition),
                self.typing
                    .strictness(definition)
                    .map_or("none", typing::StrictSource::as_str),
                preview.len()
            );
            for diagnostic in &preview {
                let _ = writeln!(
                    out,
                    "  {} {}..{} {}",
                    diagnostic.code,
                    diagnostic.span.start,
                    diagnostic.span.end,
                    render_diagnostic_args(diagnostic)
                );
                for note in &diagnostic.notes {
                    let _ = writeln!(out, "    {}", render_note(&note.message)?);
                }
            }
        }
        Ok(Some(out))
    }

    /// Returns the flow type of a binding, check site, or source span, with
    /// its provenance; see [`typing::TypingArtifact::type_of`].
    ///
    /// # Errors
    ///
    /// Returns a [`typing::TypeQueryError`] when typing did not run or the
    /// selector names nothing typed.
    ///
    /// Unlike the typing artifact's query, this one sees the source, so a
    /// parameter's or `let` binding's report says whether its type is
    /// written or inferred ([`typing::TypeReport::declaration`]).
    pub fn type_of(
        &self,
        selector: &typing::TypeSelector,
    ) -> Result<typing::TypeReport, typing::TypeQueryError> {
        let mut report = self.typing.type_of(&self.sem, selector)?;
        if let typing::TypeSubject::Binding(
            typing::Binding::Local(_) | typing::Binding::ClosureLocal { .. },
        ) = report.subject
        {
            report.declaration = self
                .annotation_sites()
                .iter()
                .find(|site| {
                    site.span == report.span
                        && matches!(site.target, AnnotationTarget::Binding { .. })
                })
                .map(AnnotationSite::declaration);
        }
        Ok(report)
    }

    /// Renders the flow types of a function's, method's, or constant's
    /// parameters, locals, and result, with their reasons, in the format of
    /// [`DumpStage::Types`]. This is the `show-types` affordance.
    ///
    /// A `binding:` id renders that binding's type, with its narrowed uses
    /// and whether its type is written or inferred; a `result:` id renders
    /// its definition's types. Binding and result lines carry their
    /// annotation target id and `annotation=written|inferred`.
    ///
    /// Returns `None` when `id` names no function, method, constant,
    /// binding, or result.
    #[must_use]
    pub fn explain_types(&self, id: &str) -> Option<String> {
        let sites = self.annotation_sites();
        let labels = |anchor| annotation_label(&sites, anchor);
        if let Some(target) = AnnotationTarget::parse(id) {
            let site = sites.iter().find(|site| site.target == target)?;
            if let AnnotationTarget::Result { definition } = target {
                return Some(
                    self.typing
                        .dump_definition_types_with(&self.sem, definition, &labels),
                );
            }
            return Some(match self.type_of(&typing::TypeSelector::Span(site.span)) {
                Ok(report) => render_binding_type(&self.sem, site, &report),
                Err(error) => format!("binding {id}\nuntyped: {error}\n"),
            });
        }
        let definition = self.definition_object(id)?;
        Some(
            self.typing
                .dump_definition_types_with(&self.sem, definition, &labels),
        )
    }

    /// Renders a contract object and the typing decisions whose reasons cite
    /// it. This is the `show-dependents` affordance.
    ///
    /// Dependents are found from the reasons the current typing facts
    /// record, so this lists what the facts rely on now, not every caller
    /// that could.
    ///
    /// Returns `None` when `id` names no contract object.
    #[must_use]
    pub fn explain_contract_dependents(&self, id: &str) -> Option<String> {
        let module = &self.sem;
        if let Some(class) = module
            .classes
            .iter()
            .find(|class| class.sealing.is_sealed() && contract_object_id(class.definition) == id)
        {
            return Some(self.explain_sealed_class_dependents(id, class));
        }
        let (definition, contract) = module
            .functions
            .iter()
            .map(|function| function.definition)
            .chain(module.generics.iter().map(|generic| generic.definition))
            .chain(module.methods.iter().map(|method| method.definition))
            .find(|definition| contract_object_id(*definition) == id)
            .and_then(|definition| Some((definition, module.contract(definition)?)))?;
        let dependents = self.typing.contract_dependents(definition);
        let mut out = String::new();
        let _ = writeln!(
            out,
            "contract {id} of {}",
            typing::definition_label(module, definition)
        );
        let _ = writeln!(
            out,
            "params: {}",
            value_contract_list_label(module, &contract.params)
        );
        let _ = writeln!(
            out,
            "results: {}",
            value_contract_list_label(module, &contract.results)
        );
        let _ = writeln!(out, "dependents: {}", dependents.len());
        for decision in dependents {
            let _ = writeln!(
                out,
                "  {} {} {} in {}",
                typing_decision_object_id(decision),
                decision.check.as_str(),
                decision.verdict.as_str(),
                typing::definition_label(module, decision.owner)
            );
        }
        Some(out)
    }

    /// Renders a sealed class's contract object: its closed world and the
    /// decisions relying on it.
    pub(super) fn explain_sealed_class_dependents(&self, id: &str, class: &sem::Class) -> String {
        let module = &self.sem;
        let dependents = self
            .typing
            .dependents(typing::TypingDependency::Sealed(class.id));
        let mut out = String::new();
        let _ = writeln!(out, "contract {id} of sealed class {}", class.name);
        let _ = writeln!(
            out,
            "closed-world: {}",
            typing::assumption_label(module, typing::Assumption::Sealed(class.id))
        );
        let _ = writeln!(out, "dependents: {}", dependents.len());
        for decision in dependents {
            let _ = writeln!(
                out,
                "  {} {} {} in {}",
                typing_decision_object_id(decision),
                decision.check.as_str(),
                decision.verdict.as_str(),
                typing::definition_label(module, decision.owner)
            );
        }
        out
    }

    /// Returns the id of the EOP object a typing dependency refers to:
    /// `contract:<definition>` for a function's, generic's, or method's
    /// contract, `constant:kN` or `accessor:cN.sM` for a constant's value or
    /// a slot read, `generic:gN` for a method set, `class:cN` for a closed
    /// built-in or host class, and `contract:<definition>` for a sealed
    /// class, whose contract is its closed world.
    #[must_use]
    pub fn dependency_object_id(&self, dependency: typing::TypingDependency) -> String {
        typing_dependency_object_id(&self.sem, dependency)
    }

    /// Fingerprint of what a claim report of these artifacts is derived
    /// from: the source text, the typing configuration, and the codegen
    /// policy. A [`ClaimReport`](crate::claims::ClaimReport) whose
    /// [`basis`](crate::claims::ClaimReport::basis) differs describes
    /// another compilation.
    #[must_use]
    pub fn claims_basis(&self) -> u64 {
        let mut builder = crate::identity::StableIdBuilder::new(CLAIMS_BASIS_DOMAIN);
        builder.mix_str(&self.source.source);
        builder.mix_str(&format!("{:?}", self.typing.config));
        builder.mix_str(self.codegen_policy.as_str());
        builder.finish()
    }

    /// Returns the claim report of the function, method, constant, or slot
    /// default `id` names: its `claims:<definition>` object, its
    /// `function:fN`, `method:mN`, `constant:kN`, or `slot:cN.sM` object, or
    /// its `def…` id. Only a slot whose default runs code has a report.
    ///
    /// The report aggregates the recorded typing decisions, what lowering
    /// did with each check, and the contracts and closed worlds they rely
    /// on; see [`crate::claims`]. Its revision is `None`: a retained
    /// session stamps its own ([`super::Session::claims`]).
    ///
    /// Returns `None` when `id` names no such definition.
    #[must_use]
    pub fn claim_report(
        &self,
        id: &str,
        detail: crate::claims::ClaimDetail,
    ) -> Option<crate::claims::ClaimReport> {
        let definition = self.claims_definition(id)?;
        let sites = self.annotation_sites();
        crate::claims::build(&self.claim_inputs(&sites), definition, detail)
    }

    /// What claim reports of these artifacts are built from.
    pub(super) fn claim_inputs<'a>(
        &'a self,
        sites: &'a [AnnotationSite],
    ) -> crate::claims::ClaimInputs<'a> {
        crate::claims::ClaimInputs {
            module: &self.sem,
            typing: &self.typing,
            lowered: self.lowered.as_ref(),
            codegen: self.codegen_policy,
            sites,
            basis: self.claims_basis(),
        }
    }

    /// Renders the claim report `id` names, as the `show-claims` affordance
    /// does; see [`Self::claim_report`].
    #[must_use]
    pub fn explain_claims(&self, id: &str, detail: crate::claims::ClaimDetail) -> Option<String> {
        self.claim_report(id, detail).map(|report| report.render())
    }

    /// The definition a claim report selector names.
    pub(super) fn claims_definition(&self, id: &str) -> Option<DefinitionId> {
        let id = id.strip_prefix("claims:").unwrap_or(id);
        if let Some(hex) = id.strip_prefix("def")
            && hex.len() == 16
            && let Ok(raw) = u64::from_str_radix(hex, 16)
        {
            return Some(DefinitionId(raw));
        }
        self.definition_object(id)
    }

    /// The definition of the function, method, constant, or slot object
    /// `id`. A slot names its default, and only when the default runs code.
    pub(super) fn definition_object(&self, id: &str) -> Option<DefinitionId> {
        let module = &self.sem;
        if id.starts_with("slot:")
            && let Some((class, slot)) = slot_object_indices(id)
        {
            let definition = module
                .classes
                .get(class)?
                .effective_slots
                .get(slot)?
                .definition;
            return module.slot_initializer(definition).map(|_| definition);
        }
        if let Some(index) = object_index(id, "function:f") {
            return module.functions.get(index).map(|item| item.definition);
        }
        if let Some(index) = object_index(id, "method:m") {
            return module.methods.get(index).map(|item| item.definition);
        }
        object_index(id, "constant:k")
            .and_then(|index| module.constants.get(index))
            .map(|item| item.definition)
    }

    /// Returns structured environment objects projected from these artifacts.
    #[must_use]
    pub fn environment_objects(&self) -> Vec<EnvironmentObject> {
        let mut objects = Vec::new();
        self.project_environment(&mut objects);
        objects
    }

    /// Projects structured environment objects from these artifacts into `sink`.
    pub fn project_environment(&self, sink: &mut dyn EnvironmentObjectSink) {
        project_session_environment(self, sink);
    }

    /// Returns compiler and host-provided environment objects.
    #[must_use]
    pub fn environment_objects_with_host(
        &self,
        host: &dyn HostEnvironmentProvider,
    ) -> Vec<EnvironmentObject> {
        let mut objects = Vec::new();
        self.project_environment_with_host(host, &mut objects);
        objects
    }

    /// Projects compiler and explicit host-provided environment objects.
    pub fn project_environment_with_host(
        &self,
        host: &dyn HostEnvironmentProvider,
        sink: &mut dyn EnvironmentObjectSink,
    ) {
        self.project_environment(sink);
        host.project_environment(sink);
    }
}
