//! Compiler session API, retained embedding sessions, and inspectable stage artifacts.
//!
//! The session layer owns source-file identity, per-stage artifact snapshots,
//! stable artifact-key reporting, dumps, edit comparisons, and the retained
//! revision-checked [`crate::session::Session`] boundary. It explicitly
//! does not own language semantics, lowering rules, runtime object storage, or
//! `execution_tape` bytecode internals.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::diagnostic::{Diagnostic, DiagnosticCode};
pub use crate::execution_trace::{
    ExecutionTrace, ExecutionTraceDetail, ExecutionTraceView, SourcePosition,
    TRACE_INSTRUCTION_LIMIT, TracedFunction, TracedHostCall, TracedInstruction, TracedLocation,
    TracedOutcome, TracedStack,
};
use crate::grammar_frontend::{
    self, FrontendParseArtifact, GrammarEnvironmentSelection, GrammarFrontendRegistry,
    GrammarParseReport,
};
use crate::identity::SourceFileId;
use crate::incremental::{ArtifactReport, QueryArtifact, QueryInvalidation};
use crate::syntax::SyntaxTree;
use crate::{ast, lower, sem, tape, typing};
/// Upstream execution evidence carried by [`ExecutionTrace`]: recorded
/// values, host and final outcomes, instruction outcomes and replay.
pub use execution_tape::recording;
/// What an unhandled `<type-error>` reports, in
/// [`RuntimeResult::UnhandledCondition`] and
/// [`FunctionCallError::UnhandledCondition`].
pub use interloko_runtime::TypeErrorReport;
/// What an unhandled `<no-applicable-method>` reports, in
/// [`RuntimeResult::UnhandledCondition`] and
/// [`FunctionCallError::UnhandledCondition`].
pub use interloko_runtime::{ConstantCycleReport, NoApplicableMethodReport};
/// Runtime heap accounting reported by [`FunctionCallOutcome::turn`].
pub use interloko_runtime::{HeapStats, TurnStats};

mod dispatch;
mod dump;
mod eop;
mod execution;
mod grammar_dump;
mod incremental;
mod mutation;
mod retained;
#[cfg(test)]
mod tests;

pub use crate::lower::CheckCodegen;
pub use dispatch::{
    DispatchMethodCandidate, DispatchMethodRejection, DispatchSiteKey, DispatchSiteOwner,
    DispatchSiteOwnerKind, DispatchSiteRecord,
};
use dispatch::{
    class_label, dispatch_methods, generic_contract_label, generic_label, method_label, send_label,
};
pub use dump::DumpStage;
use dump::*;
pub use eop::{
    AffordanceFacet, ArtifactFacet, DocumentationFacet, EnvironmentAffordance, EnvironmentKind,
    EnvironmentObject, EnvironmentObjectId, EnvironmentObjectSink, EnvironmentOrigin,
    EnvironmentStorage, ExecutionFacet, HostEnvironmentProvider, InspectionFacet,
    PresentationFacet, SourceFacet, TypingFacet,
};
use eop::{
    annotation_label, grammar_package_object_id, grammar_resource_object_id,
    grammar_resource_paths, grammar_rule_resource_path, object_index, typing_decision_object_id,
    typing_policy_label,
};
pub(crate) use eop::{fix_offers, typing_dependency_object_id};
pub use execution::{
    CallServices, FunctionCallError, FunctionCallOutcome, FunctionValue, FunctionValueKind,
    HostFunctionFailure, HostFunctionHandler, RunLimits, RuntimeMode, RuntimeResult,
    SessionRuntime, loko_trap,
};
use execution::{run_main, run_main_with_trace};
use grammar_dump::*;
pub(crate) use incremental::param_names;
use incremental::{
    ArtifactMetricEntry, ArtifactTimingCollector, artifact_fingerprint, artifact_work_units,
    build_artifact_metrics, contract_changes, diff_artifacts, measure_elapsed, paired_definitions,
};
pub use incremental::{
    ArtifactMetrics, ArtifactMetricsReport, CacheAction, CacheArtifactReport, DefinitionChange,
    DefinitionChangeKind, DefinitionReport, IncrementalCompilerSession, IncrementalUpdate,
    SessionDiff,
};
use mutation::leading_doc_comments_for_span;
pub use mutation::{
    AnnotationOutcome, AppliedMutation, MutationEffect, MutationError, MutationOutcome,
    RecomputeStrategy, ReplayFailure, ReplayOutcome, RewindError, RewindOutcome, SessionMutation,
    SourceFormKind, SourceFormOrigin, SourceFormProvenance, SourceParseView, StrictFixOffer,
    SyntaxNodeSummary, SyntaxTokenSummary, TopLevelFormKind, TopLevelFormSpan,
};
pub use retained::{Session, SessionError};

const fn is_syntax_failure(code: DiagnosticCode) -> bool {
    matches!(
        code,
        DiagnosticCode::SyntaxExpectedExpression | DiagnosticCode::SyntaxExpectedToken
    )
}

/// What lowering and tape emission produced for one module.
struct Emitted {
    lowered: Option<lower::Module>,
    lower_error: Option<lower::LowerError>,
    tape: Option<tape::TapeModule>,
    tape_error: Option<tape::TapeError>,
}

/// Named source file accepted by a compiler session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceFile {
    /// Stable source file id.
    pub id: SourceFileId,
    /// Caller-facing source name or path.
    pub name: String,
    /// Source text.
    pub source: String,
    /// Grammar environment selected for this source.
    pub grammar_environment: GrammarEnvironmentSelection,
}

impl SourceFile {
    /// Creates a named source file using `name` as the stable identity input.
    #[must_use]
    pub fn named(name: &str, source: &str) -> Self {
        Self::with_id(SourceFileId::from_path(name), name, source)
    }

    /// Creates a named source file using `name` as the stable identity input
    /// and an explicit grammar environment.
    #[must_use]
    pub fn named_with_grammar(
        name: &str,
        source: &str,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> Self {
        Self::with_id_and_grammar(
            SourceFileId::from_path(name),
            name,
            source,
            grammar_environment,
        )
    }

    /// Creates a named source file with an explicit id.
    #[must_use]
    pub fn with_id(id: SourceFileId, name: &str, source: &str) -> Self {
        Self::with_id_and_grammar(id, name, source, GrammarEnvironmentSelection::base_loko())
    }

    /// Creates a named source file with an explicit id and grammar environment.
    #[must_use]
    pub fn with_id_and_grammar(
        id: SourceFileId,
        name: &str,
        source: &str,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> Self {
        Self {
            id,
            name: name.to_string(),
            source: source.to_string(),
            grammar_environment,
        }
    }
}

/// Fully inspected compilation artifacts for one source file.
#[derive(Clone, Debug)]
pub struct SessionArtifacts {
    /// Source file.
    pub source: SourceFile,
    /// Grammar frontend registry used for this compilation.
    pub grammar_registry: GrammarFrontendRegistry,
    /// Host-backed metaobject registry used for this compilation.
    pub host_registry: sem::HostMetaRegistry,
    /// Parsed syntax tree.
    pub syntax: SyntaxTree,
    /// Grammar frontend parse report.
    pub grammar_parse: GrammarParseReport,
    /// Surface AST.
    pub ast: ast::Module,
    /// Semantic IR.
    pub sem: sem::Module,
    /// Lowered executable IR, when lowering succeeded.
    pub lowered: Option<lower::Module>,
    /// Lowering error, when lowering failed.
    pub lower_error: Option<lower::LowerError>,
    /// Verified tape module, when emission succeeded.
    pub tape: Option<tape::TapeModule>,
    /// Tape emission error, when emission failed.
    pub tape_error: Option<tape::TapeError>,
    /// Aggregated diagnostics from the compiler pipeline, including advisory
    /// soft typing warnings.
    pub diagnostics: Vec<Diagnostic>,
    /// Soft typing decisions and the configuration they were reported under.
    /// The runtime does not consult it, but its error-severity findings, such
    /// as strict typing's, block running like any other error.
    pub typing: typing::TypingArtifact,
    /// Runtime result when [`RuntimeMode::RunMain`] or tracing was requested
    /// and compilation reported no errors. `None` when running was not
    /// requested or errors blocked it; [`SessionArtifacts::check_runnable`]
    /// says which errors.
    pub runtime_result: Option<RuntimeResult>,
    /// Captured runtime trace when traced execution was requested.
    pub runtime_trace: Option<ExecutionTrace>,
    /// Live EOP mutation log in application order. Read through
    /// [`SessionArtifacts::mutations`]; the field stays private so the
    /// invariant "log drives provenance" is enforced at the type level.
    mutations: Vec<AppliedMutation>,
    /// Pristine source text fixed at first compile. Preserved byte-for-byte
    /// across every mutation rebuild so the session can recompose
    /// `source.source` from `pristine_source + mutations` on demand
    /// (rewind uses this; the existing `apply_mutation` path uses it too,
    /// instead of appending in place to `source.source`).
    pristine_source: String,
    /// Stable id counter for the next session event. Incremented on every
    /// successful `apply_mutation` and preserved (not reset) across every
    /// `rewind_to`. Together with the log, this guarantees mutation ids are
    /// never reused: a dropped entry's id is permanently retired.
    next_mutation_id: u32,
    /// Codegen policy these artifacts were compiled under. Read through
    /// [`SessionArtifacts::codegen_policy`].
    codegen_policy: lower::CodegenPolicy,
    /// The limits calls of these artifacts run under; see
    /// [`SessionArtifacts::run_limits`].
    run_limits: RunLimits,
    invalidation: QueryInvalidation,
    artifact_metrics: Vec<ArtifactMetricEntry>,
}

impl SessionArtifacts {
    /// Returns stable artifact reports for this compilation.
    #[must_use]
    pub fn artifact_reports(&self) -> Vec<ArtifactReport> {
        self.invalidation.artifact_reports()
    }

    /// Returns stable artifact reports with work and timing metrics.
    #[must_use]
    pub fn artifact_metrics(&self) -> Vec<ArtifactMetricsReport> {
        self.invalidation
            .artifact_reports()
            .into_iter()
            .map(|report| ArtifactMetricsReport {
                artifact: report.artifact,
                key: report.key,
                metrics: self.metrics_for(report.artifact),
            })
            .collect()
    }

    /// Returns metrics for one query artifact.
    #[must_use]
    pub fn metrics_for(&self, artifact: QueryArtifact) -> ArtifactMetrics {
        self.artifact_metrics
            .iter()
            .find(|entry| entry.artifact == artifact)
            .map_or_else(
                || ArtifactMetrics {
                    work_units: artifact_work_units(artifact, self),
                    ..ArtifactMetrics::default()
                },
                |entry| entry.metrics,
            )
    }

    /// Returns these artifacts with soft typing diagnostics re-derived under
    /// `config`.
    ///
    /// Typing decisions do not depend on the configuration, so nothing is
    /// re-checked or recompiled: only the typing artifact's diagnostics and the
    /// aggregated diagnostic list change. A recorded run of `main` is kept
    /// unless the new diagnostics include errors, which block running.
    #[must_use]
    pub fn with_typing_config(&self, config: typing::TypingConfig) -> Self {
        let mut artifacts = self.clone();
        let mut timings = ArtifactTimingCollector::default();
        let (typing, elapsed_nanos) =
            measure_elapsed(|| self.typing.with_config(&self.sem, config));
        timings.record(QueryArtifact::Typing, elapsed_nanos);
        let (diagnostics, elapsed_nanos) = measure_elapsed(|| {
            aggregate_diagnostics(
                &self.sem,
                &typing,
                self.lower_error.as_ref(),
                self.tape_error.as_ref(),
            )
        });
        timings.record(QueryArtifact::Diagnostics, elapsed_nanos);
        artifacts.typing = typing;
        artifacts.diagnostics = diagnostics;
        if artifacts.has_errors() {
            artifacts.runtime_result = None;
            artifacts.runtime_trace = None;
        }
        artifacts.artifact_metrics = build_artifact_metrics(&artifacts, &timings);
        artifacts
    }

    /// Returns what the generated code does with the check `decision`
    /// classifies: [`CheckCodegen::Kept`] unless lowering acted on it under
    /// [`lower::CodegenPolicy::Proved`].
    #[must_use]
    pub fn check_codegen(&self, decision: &typing::TypingDecision) -> CheckCodegen {
        self.lowered.as_ref().map_or(CheckCodegen::Kept, |lowered| {
            lowered.check_codegen(decision.owner, decision.site)
        })
    }

    /// Returns the codegen policy these artifacts were compiled under.
    #[must_use]
    pub const fn codegen_policy(&self) -> lower::CodegenPolicy {
        self.codegen_policy
    }

    /// Returns the limits calls of these artifacts run under, and the
    /// runtimes [`Self::runtime`] makes start with.
    #[must_use]
    pub const fn run_limits(&self) -> RunLimits {
        self.run_limits
    }

    /// Returns these artifacts lowered again under codegen `policy`.
    ///
    /// Typing decisions do not depend on the policy, so nothing before
    /// lowering is re-derived: the module is lowered again from the recorded
    /// semantic and typing artifacts, and the tape emitted from it. The
    /// previous run's result belongs to the previous tape and is dropped.
    #[must_use]
    pub fn with_codegen_policy(&self, policy: lower::CodegenPolicy) -> Self {
        let mut artifacts = self.clone();
        let mut timings = ArtifactTimingCollector::default();
        let Emitted {
            lowered,
            lower_error,
            tape,
            tape_error,
        } = lower_and_emit(&self.sem, &self.typing, policy, &mut timings);
        let (diagnostics, elapsed_nanos) = measure_elapsed(|| {
            aggregate_diagnostics(
                &self.sem,
                &self.typing,
                lower_error.as_ref(),
                tape_error.as_ref(),
            )
        });
        timings.record(QueryArtifact::Diagnostics, elapsed_nanos);
        artifacts.codegen_policy = policy;
        artifacts.invalidation = QueryInvalidation::for_module(&self.sem, &self.typing, policy);
        artifacts.lowered = lowered;
        artifacts.lower_error = lower_error;
        artifacts.tape = tape;
        artifacts.tape_error = tape_error;
        artifacts.diagnostics = diagnostics;
        artifacts.runtime_result = None;
        artifacts.runtime_trace = None;
        artifacts.artifact_metrics = build_artifact_metrics(&artifacts, &timings);
        artifacts
    }

    /// Returns true when any aggregated diagnostic is an error.
    ///
    /// Warnings are advisory: a compilation whose only diagnostics are
    /// warnings still produced its lowered module and tape.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// Returns true when lowering or tape emission failed after semantic
    /// analysis accepted the program: an internal compiler error, which the
    /// aggregated diagnostics report with a `lower.*` or `tape.*` code.
    #[must_use]
    pub fn emission_failed(&self) -> bool {
        matches!(
            self.lower_error,
            Some(lower::LowerError::InvalidSemantic { .. })
        ) || matches!(
            self.tape_error,
            Some(tape::TapeError::InvalidLowered { .. } | tape::TapeError::Build { .. })
        )
    }

    /// Returns the preserved frontend parse artifact.
    ///
    /// This is the stable bridge between grammar parsing and CST projection:
    /// it records which grammar activation parsed the source, which source
    /// variant was consumed, and the owned parse-tree projection when parsing
    /// succeeded.
    #[must_use]
    pub const fn frontend_parse_artifact(&self) -> &FrontendParseArtifact {
        &self.grammar_parse.frontend_parse
    }

    /// Returns the next session event id that would be assigned to a
    /// fresh `apply_mutation`. Preserved across rewind; may be strictly
    /// greater than `self.mutations().last().map(|e| e.mutation_id) + 1`
    /// when a tail of mutations was dropped.
    #[must_use]
    pub const fn next_mutation_id(&self) -> u32 {
        self.next_mutation_id
    }

    /// Returns this artifact set's source file identity.
    #[must_use]
    pub const fn source_file(&self) -> SourceFileId {
        self.source.id
    }
}

/// In-memory compiler session.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompilerSession {
    files: Vec<SourceFile>,
    grammar_registry: GrammarFrontendRegistry,
    typing_config: typing::TypingConfig,
    codegen_policy: lower::CodegenPolicy,
    run_limits: RunLimits,
}

impl CompilerSession {
    /// Creates an empty session.
    #[must_use]
    pub fn new() -> Self {
        Self::with_grammar_registry(GrammarFrontendRegistry::builtin())
    }

    /// Creates an empty session with an explicit grammar frontend registry.
    #[must_use]
    pub const fn with_grammar_registry(grammar_registry: GrammarFrontendRegistry) -> Self {
        Self {
            files: Vec::new(),
            grammar_registry,
            typing_config: typing::TypingConfig::soft(),
            codegen_policy: lower::CodegenPolicy::Proved,
            run_limits: RunLimits::DEFAULT,
        }
    }

    /// Returns the grammar frontend registry owned by this session.
    #[must_use]
    pub const fn grammar_registry(&self) -> GrammarFrontendRegistry {
        self.grammar_registry
    }

    /// Returns the soft typing configuration used by this session's compiles.
    #[must_use]
    pub const fn typing_config(&self) -> typing::TypingConfig {
        self.typing_config
    }

    /// Sets the soft typing configuration used by future compiles.
    pub fn set_typing_config(&mut self, config: typing::TypingConfig) {
        self.typing_config = config;
    }

    /// Returns the codegen policy used by this session's compiles.
    #[must_use]
    pub const fn codegen_policy(&self) -> lower::CodegenPolicy {
        self.codegen_policy
    }

    /// Sets the codegen policy used by future compiles.
    pub fn set_codegen_policy(&mut self, policy: lower::CodegenPolicy) {
        self.codegen_policy = policy;
    }

    /// Returns the limits the artifacts this session compiles run under.
    #[must_use]
    pub const fn run_limits(&self) -> RunLimits {
        self.run_limits
    }

    /// Sets the limits the artifacts of future compiles run under: a
    /// compile's run of `main`, their calls, and the runtimes they make.
    pub fn set_run_limits(&mut self, limits: RunLimits) {
        self.run_limits = limits;
    }

    /// Adds a named source file and returns its id.
    pub fn add_source(&mut self, name: &str, source: &str) -> SourceFileId {
        let file = SourceFile::named(name, source);
        let id = file.id;
        self.files.push(file);
        id
    }

    /// Adds a named source file with an explicit grammar environment.
    pub fn add_source_with_grammar(
        &mut self,
        name: &str,
        source: &str,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> SourceFileId {
        let file = SourceFile::named_with_grammar(name, source, grammar_environment);
        let id = file.id;
        self.files.push(file);
        id
    }

    /// Adds a source file with an explicit id.
    pub fn add_source_with_id(&mut self, id: SourceFileId, name: &str, source: &str) {
        self.files.push(SourceFile::with_id(id, name, source));
    }

    /// Adds a source file with an explicit id and grammar environment.
    pub fn add_source_with_id_and_grammar(
        &mut self,
        id: SourceFileId,
        name: &str,
        source: &str,
        grammar_environment: GrammarEnvironmentSelection,
    ) {
        self.files.push(SourceFile::with_id_and_grammar(
            id,
            name,
            source,
            grammar_environment,
        ));
    }

    /// Changes one source file's grammar environment.
    pub fn set_grammar_environment(
        &mut self,
        id: SourceFileId,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> Option<()> {
        let file = self.files.iter_mut().find(|file| file.id == id)?;
        file.grammar_environment = grammar_environment;
        Some(())
    }

    /// Returns a source file by id.
    #[must_use]
    pub fn source(&self, id: SourceFileId) -> Option<&SourceFile> {
        self.files.iter().find(|file| file.id == id)
    }

    /// Compiles one source by id.
    #[must_use]
    pub fn compile(&self, id: SourceFileId, mode: RuntimeMode) -> Option<SessionArtifacts> {
        self.source(id).map(|file| {
            compile_file_with_grammar_registry(
                file,
                mode,
                self.grammar_registry,
                self.typing_config,
                self.codegen_policy,
                self.run_limits,
            )
        })
    }

    /// Compiles one source by id with explicit host-backed metadata.
    #[must_use]
    pub fn compile_with_host_registry(
        &self,
        id: SourceFileId,
        mode: RuntimeMode,
        registry: &sem::HostMetaRegistry,
    ) -> Option<SessionArtifacts> {
        self.source(id).map(|file| {
            compile_file_with_registries(
                file,
                mode,
                self.grammar_registry,
                registry,
                self.typing_config,
                self.codegen_policy,
                self.run_limits,
            )
        })
    }

    /// Compiles a named source without storing it in the session.
    #[must_use]
    pub fn compile_source(name: &str, source: &str, mode: RuntimeMode) -> SessionArtifacts {
        compile_file(&SourceFile::named(name, source), mode)
    }

    /// Compiles a named source with an explicit grammar frontend registry
    /// without storing it in a session.
    #[must_use]
    pub fn compile_source_with_registry(
        name: &str,
        source: &str,
        mode: RuntimeMode,
        grammar_registry: GrammarFrontendRegistry,
    ) -> SessionArtifacts {
        compile_file_with_grammar_registry(
            &SourceFile::named(name, source),
            mode,
            grammar_registry,
            typing::TypingConfig::default(),
            lower::CodegenPolicy::default(),
            RunLimits::default(),
        )
    }

    /// Compiles a named source with an explicit grammar environment without
    /// storing it in the session.
    #[must_use]
    pub fn compile_source_with_grammar(
        name: &str,
        source: &str,
        mode: RuntimeMode,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> SessionArtifacts {
        compile_file(
            &SourceFile::named_with_grammar(name, source, grammar_environment),
            mode,
        )
    }

    /// Compiles a named source with host-backed metaobject declarations.
    #[must_use]
    pub fn compile_source_with_host_registry(
        name: &str,
        source: &str,
        mode: RuntimeMode,
        registry: &sem::HostMetaRegistry,
    ) -> SessionArtifacts {
        compile_file_with_host_registry(&SourceFile::named(name, source), mode, registry)
    }

    /// Compiles a named source with host-backed metadata and an explicit
    /// grammar environment.
    #[must_use]
    pub fn compile_source_with_grammar_and_host_registry(
        name: &str,
        source: &str,
        mode: RuntimeMode,
        grammar_environment: GrammarEnvironmentSelection,
        registry: &sem::HostMetaRegistry,
    ) -> SessionArtifacts {
        compile_file_with_host_registry(
            &SourceFile::named_with_grammar(name, source, grammar_environment),
            mode,
            registry,
        )
    }

    /// Compiles source with an explicit source file id without storing it.
    #[must_use]
    pub fn compile_source_with_id(
        id: SourceFileId,
        name: &str,
        source: &str,
        mode: RuntimeMode,
    ) -> SessionArtifacts {
        compile_file(&SourceFile::with_id(id, name, source), mode)
    }

    /// Compiles source with an explicit source file id and grammar environment
    /// without storing it.
    #[must_use]
    pub fn compile_source_with_id_and_grammar(
        id: SourceFileId,
        name: &str,
        source: &str,
        mode: RuntimeMode,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> SessionArtifacts {
        compile_file(
            &SourceFile::with_id_and_grammar(id, name, source, grammar_environment),
            mode,
        )
    }

    /// Compiles source with an explicit source file id and host-backed registry.
    #[must_use]
    pub fn compile_source_with_id_and_host_registry(
        id: SourceFileId,
        name: &str,
        source: &str,
        mode: RuntimeMode,
        registry: &sem::HostMetaRegistry,
    ) -> SessionArtifacts {
        compile_file_with_host_registry(&SourceFile::with_id(id, name, source), mode, registry)
    }

    /// Compiles source with an explicit source file id, grammar environment,
    /// and host-backed registry.
    #[must_use]
    pub fn compile_source_with_id_grammar_and_host_registry(
        id: SourceFileId,
        name: &str,
        source: &str,
        mode: RuntimeMode,
        grammar_environment: GrammarEnvironmentSelection,
        registry: &sem::HostMetaRegistry,
    ) -> SessionArtifacts {
        compile_file_with_host_registry(
            &SourceFile::with_id_and_grammar(id, name, source, grammar_environment),
            mode,
            registry,
        )
    }

    /// Diffs two source versions.
    #[must_use]
    pub fn diff(before: &SessionArtifacts, after: &SessionArtifacts) -> SessionDiff {
        diff_artifacts(before, after)
    }
}

fn compile_file(file: &SourceFile, mode: RuntimeMode) -> SessionArtifacts {
    compile_file_with_grammar_registry(
        file,
        mode,
        GrammarFrontendRegistry::builtin(),
        typing::TypingConfig::default(),
        lower::CodegenPolicy::default(),
        RunLimits::default(),
    )
}

fn compile_file_with_grammar_registry(
    file: &SourceFile,
    mode: RuntimeMode,
    grammar_registry: GrammarFrontendRegistry,
    typing_config: typing::TypingConfig,
    codegen_policy: lower::CodegenPolicy,
    run_limits: RunLimits,
) -> SessionArtifacts {
    compile_file_with_registries(
        file,
        mode,
        grammar_registry,
        &sem::HostMetaRegistry::new(),
        typing_config,
        codegen_policy,
        run_limits,
    )
}

fn compile_file_with_host_registry(
    file: &SourceFile,
    mode: RuntimeMode,
    registry: &sem::HostMetaRegistry,
) -> SessionArtifacts {
    compile_file_with_registries(
        file,
        mode,
        GrammarFrontendRegistry::builtin(),
        registry,
        typing::TypingConfig::default(),
        lower::CodegenPolicy::default(),
        RunLimits::default(),
    )
}

pub(crate) fn compile_file_with_registries(
    file: &SourceFile,
    mode: RuntimeMode,
    grammar_registry: GrammarFrontendRegistry,
    registry: &sem::HostMetaRegistry,
    typing_config: typing::TypingConfig,
    codegen_policy: lower::CodegenPolicy,
    run_limits: RunLimits,
) -> SessionArtifacts {
    let mut timings = ArtifactTimingCollector::default();
    let (source, elapsed_nanos) = measure_elapsed(|| file.clone());
    timings.record(QueryArtifact::Source, elapsed_nanos);
    let (grammar_environment, elapsed_nanos) = measure_elapsed(|| file.grammar_environment.clone());
    timings.record(QueryArtifact::EnvironmentResolution, elapsed_nanos);
    let (grammar_parse, elapsed_nanos) = measure_elapsed(|| {
        grammar_frontend::parse_file_with_registry(
            file.id,
            &file.source,
            grammar_environment,
            &grammar_registry,
        )
    });
    timings.record(QueryArtifact::GrammarParse, elapsed_nanos);
    let (_, elapsed_nanos) = measure_elapsed(|| grammar_parse.grammar_stack.grammars.len());
    timings.record(QueryArtifact::GrammarStack, elapsed_nanos);
    let (syntax, elapsed_nanos) = measure_elapsed(|| grammar_parse.syntax.clone());
    timings.record(QueryArtifact::Parse, elapsed_nanos);
    let (ast, elapsed_nanos) =
        measure_elapsed(|| ast::lower_with_frontend_forms(&syntax, &grammar_parse.staged_regions));
    timings.record(QueryArtifact::Ast, elapsed_nanos);
    let (sem, elapsed_nanos) = measure_elapsed(|| sem::lower_with_host_registry(&ast, registry));
    timings.record(QueryArtifact::Bind, elapsed_nanos);
    let (typing, elapsed_nanos) = measure_elapsed(|| typing::analyze(&sem, typing_config));
    timings.record(QueryArtifact::Typing, elapsed_nanos);
    let invalidation = QueryInvalidation::for_module(&sem, &typing, codegen_policy);

    let Emitted {
        lowered,
        lower_error,
        tape,
        tape_error,
    } = lower_and_emit(&sem, &typing, codegen_policy, &mut timings);
    let (diagnostics, elapsed_nanos) = measure_elapsed(|| {
        aggregate_diagnostics(&sem, &typing, lower_error.as_ref(), tape_error.as_ref())
    });
    timings.record(QueryArtifact::Diagnostics, elapsed_nanos);
    // Errors block running, typing errors included, though the code they
    // report on was lowered: see `SessionArtifacts::check_runnable`.
    let runnable = tape
        .as_ref()
        .filter(|_| !diagnostics.iter().any(Diagnostic::is_error));
    let ((runtime_result, runtime_trace), elapsed_nanos) = measure_elapsed(|| match mode {
        RuntimeMode::CompileOnly => (None, None),
        RuntimeMode::RunMain => (
            runnable.map(|tape| run_main(&sem, registry, tape, run_limits)),
            None,
        ),
        RuntimeMode::RunMainTraced { detail } => runnable.map_or((None, None), |tape| {
            let (result, trace) =
                run_main_with_trace(&sem, registry, tape, run_limits, Some(detail));
            (Some(result), trace)
        }),
    });
    timings.record(QueryArtifact::RuntimeResult, elapsed_nanos);

    let pristine_source = source.source.clone();
    let mut artifacts = SessionArtifacts {
        source,
        grammar_registry,
        host_registry: registry.clone(),
        syntax,
        grammar_parse,
        ast,
        sem,
        lowered,
        lower_error,
        tape,
        tape_error,
        diagnostics,
        typing,
        runtime_result,
        runtime_trace,
        mutations: Vec::new(),
        pristine_source,
        next_mutation_id: 0,
        codegen_policy,
        run_limits,
        invalidation,
        artifact_metrics: Vec::new(),
    };
    artifacts.artifact_metrics = build_artifact_metrics(&artifacts, &timings);
    artifacts
}

/// Lowers `sem` under `codegen_policy`, acting on `typing`'s facts when the
/// policy allows, and emits the tape.
fn lower_and_emit(
    sem: &sem::Module,
    typing: &typing::TypingArtifact,
    codegen_policy: lower::CodegenPolicy,
    timings: &mut ArtifactTimingCollector,
) -> Emitted {
    let ((lowered, lower_error), elapsed_nanos) =
        measure_elapsed(|| match lower::lower(sem, typing, codegen_policy) {
            Ok(module) => (Some(module), None),
            Err(error) => (None, Some(error)),
        });
    timings.record(QueryArtifact::LoweredModule, elapsed_nanos);
    let ((tape, tape_error), elapsed_nanos) = measure_elapsed(|| match &lowered {
        Some(lowered) => match tape::emit(lowered) {
            Ok(module) => (Some(module), None),
            Err(error) => (None, Some(error)),
        },
        None => (None, None),
    });
    timings.record(QueryArtifact::TapeProgram, elapsed_nanos);
    Emitted {
        lowered,
        lower_error,
        tape,
        tape_error,
    }
}

/// Aggregates every compile stage's diagnostics into the session's single
/// diagnostic list: semantic diagnostics first, then soft typing findings,
/// then any internal lowering or tape emission failure.
///
/// A program semantic analysis accepted must lower and emit. When it does
/// not, the failure is a compiler bug, and it is reported here as an error
/// diagnostic rather than left for callers to notice a missing tape.
fn aggregate_diagnostics(
    sem: &sem::Module,
    typing: &typing::TypingArtifact,
    lower_error: Option<&lower::LowerError>,
    tape_error: Option<&tape::TapeError>,
) -> Vec<Diagnostic> {
    sem.diagnostics
        .iter()
        .chain(&typing.diagnostics)
        .cloned()
        .chain(lower_error.and_then(lower::LowerError::diagnostic))
        .chain(tape_error.and_then(tape::TapeError::diagnostic))
        .collect()
}
