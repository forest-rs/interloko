//! Incremental compilation cache, artifact metrics, session diffs, and structural fingerprinting.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::annotation;
use crate::diagnostic::{
    Diagnostic, DiagnosticArg, DiagnosticArgValue, DiagnosticLabelStyle, DiagnosticMessage,
};
use crate::grammar_frontend::{GrammarEnvironmentSelection, GrammarFrontendRegistry};
use crate::identity::{ArtifactKey, DefinitionId, DefinitionKind, SourceFileId, StableIdBuilder};
use crate::incremental::{ArtifactEdge, ArtifactReport, QueryArtifact};
use crate::{ast, lower, sem, typing};

use super::*;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct ArtifactMetricEntry {
    pub(super) artifact: QueryArtifact,
    pub(super) metrics: ArtifactMetrics,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct ArtifactFingerprint(pub(super) u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CachedArtifact {
    pub(super) artifact: QueryArtifact,
    pub(super) key: ArtifactKey,
    pub(super) fingerprint: ArtifactFingerprint,
}

/// Pairs the function, method, and constant definitions of two modules by
/// position, or `None` when the modules do not define the same number of
/// each kind.
pub(super) fn paired_definitions(
    before: &ast::Module,
    after: &ast::Module,
) -> Option<Vec<(DefinitionId, DefinitionId)>> {
    if before.classes.len() != after.classes.len()
        || before.generics.len() != after.generics.len()
        || before.functions.len() != after.functions.len()
        || before.methods.len() != after.methods.len()
        || before.constants.len() != after.constants.len()
    {
        return None;
    }
    let functions = before
        .functions
        .iter()
        .zip(&after.functions)
        .map(|(old, new)| (old.definition, new.definition));
    let methods = before
        .methods
        .iter()
        .zip(&after.methods)
        .map(|(old, new)| (old.definition, new.definition));
    let constants = before
        .constants
        .iter()
        .zip(&after.constants)
        .map(|(old, new)| (old.definition, new.definition));
    Some(functions.chain(methods).chain(constants).collect())
}

/// The source names of a function's or method's parameters, in call order.
pub(crate) fn param_names(module: &sem::Module, definition: DefinitionId) -> Vec<String> {
    let (locals, params) = if let Some(function) = module
        .functions
        .iter()
        .find(|function| function.definition == definition)
    {
        (&function.locals, &function.params)
    } else if let Some(method) = module
        .methods
        .iter()
        .find(|method| method.definition == definition)
    {
        (&method.locals, &method.params)
    } else {
        return Vec::new();
    };
    params
        .iter()
        .map(|param| {
            locals
                .iter()
                .find(|local| local.id == *param)
                .map_or_else(|| format!("{}", param.0), |local| local.name.clone())
        })
        .collect()
}

/// Every contract value that differs between `before` and `after`, for
/// definitions paired across an edit (`pairs` maps old ids to new ones;
/// generics keep their ids), in pair order.
///
/// Values are compared in `after`'s class hierarchy: the edits that report
/// contract changes keep every class, so class ids agree.
pub(super) fn contract_changes(
    before: &sem::Module,
    after: &sem::Module,
    pairs: &[(DefinitionId, DefinitionId)],
) -> Vec<annotation::ContractChange> {
    use annotation::{ContractChange, ContractDirection};
    use interloko_model::contract::ContractPosition;

    let generics = after
        .generics
        .iter()
        .map(|generic| (generic.definition, generic.definition));
    let mut out = Vec::new();
    for (old_id, new_id) in pairs.iter().copied().chain(generics) {
        let (Some(old), Some(new)) = (before.contract(old_id), after.contract(new_id)) else {
            continue;
        };
        if old == new {
            continue;
        }
        let names = param_names(after, new_id);
        let label = typing::definition_label(after, new_id);
        let positions = old
            .params
            .iter()
            .zip(&new.params)
            .enumerate()
            .map(|(index, values)| (ContractPosition::Parameter(index), values))
            .chain(
                old.results
                    .iter()
                    .zip(&new.results)
                    .enumerate()
                    .map(|(index, values)| (ContractPosition::Result(index), values)),
            );
        for (position, (old_value, new_value)) in positions {
            if old_value == new_value {
                continue;
            }
            let narrower = new_value.ty.is_subtype(&old_value.ty, after);
            let wider = old_value.ty.is_subtype(&new_value.ty, after);
            let direction = match (narrower, wider) {
                (true, false) => ContractDirection::Narrowed,
                (false, true) => ContractDirection::Widened,
                _ => ContractDirection::Changed,
            };
            let name = match position {
                ContractPosition::Parameter(index) => names.get(index).cloned(),
                ContractPosition::Result(_) => None,
            };
            out.push(ContractChange {
                definition: new_id,
                label: label.clone(),
                position,
                name,
                before: format!("{}", old_value.display(before)),
                after: format!("{}", new_value.display(after)),
                direction,
            });
        }
    }
    out
}

/// Diff between two compiled source versions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionDiff {
    /// Definitions present in both versions with equal fingerprints.
    pub preserved: Vec<DefinitionReport>,
    /// Added, removed, or modified definitions.
    pub changed: Vec<DefinitionChange>,
    /// Query artifacts affected by the detected edit shape.
    pub affected: Vec<ArtifactReport>,
}

impl SessionDiff {
    /// Renders this diff as text.
    #[must_use]
    pub fn dump(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "preserved definitions:");
        for definition in &self.preserved {
            let _ = writeln!(
                out,
                "  {} {:?} {}",
                definition.id, definition.kind, definition.name
            );
        }
        let _ = writeln!(out, "changed definitions:");
        for change in &self.changed {
            let _ = writeln!(
                out,
                "  {:?} {} {:?} {}",
                change.change, change.definition.id, change.definition.kind, change.definition.name
            );
        }
        let _ = writeln!(out, "affected artifacts:");
        for report in &self.affected {
            let _ = writeln!(out, "  {} {}", report.key, artifact_label(report.artifact));
        }
        out
    }
}

/// Stable definition report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefinitionReport {
    /// Stable definition id.
    pub id: DefinitionId,
    /// Definition kind.
    pub kind: DefinitionKind,
    /// Display name.
    pub name: String,
}

/// Kind of definition change.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DefinitionChangeKind {
    /// Definition was added.
    Added,
    /// Definition was removed.
    Removed,
    /// Definition kept its id but changed content.
    Modified,
}

/// Changed definition report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefinitionChange {
    /// Definition report.
    pub definition: DefinitionReport,
    /// Change kind.
    pub change: DefinitionChangeKind,
}

/// Incremental compiler session with an in-memory artifact cache.
///
/// This session owns source edit state and cache reporting. It reuses the
/// grammar frontend, AST lowering, semantic lowering, executable IR lowering,
/// tape emission, and runtime execution stages.
#[derive(Clone, Debug, Default)]
pub struct IncrementalCompilerSession {
    files: Vec<CachedSourceFile>,
    grammar_registry: GrammarFrontendRegistry,
    typing_config: typing::TypingConfig,
    codegen_policy: lower::CodegenPolicy,
    run_limits: RunLimits,
}

impl IncrementalCompilerSession {
    /// Creates an empty incremental session.
    #[must_use]
    pub fn new() -> Self {
        Self::with_grammar_registry(GrammarFrontendRegistry::builtin())
    }

    /// Creates an empty incremental session with an explicit grammar frontend registry.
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
    ///
    /// A later compile of an unchanged source re-derives typing diagnostics
    /// from cached decisions; nothing else is recompiled.
    pub fn set_typing_config(&mut self, config: typing::TypingConfig) {
        self.typing_config = config;
    }

    /// Returns the codegen policy used by this session's compiles.
    #[must_use]
    pub const fn codegen_policy(&self) -> lower::CodegenPolicy {
        self.codegen_policy
    }

    /// Sets the codegen policy used by future compiles.
    ///
    /// The policy is an input separate from the typing configuration. A
    /// later compile of an unchanged source records the new policy and
    /// recompiles only what depends on it, which is nothing until lowering
    /// consults it.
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

    /// Adds a named source file and returns its stable id.
    pub fn add_source(&mut self, name: &str, source: &str) -> SourceFileId {
        let file = SourceFile::named(name, source);
        let id = file.id;
        self.files.push(CachedSourceFile::new(file));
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
        self.files.push(CachedSourceFile::new(file));
        id
    }

    /// Adds a source file with an explicit stable id.
    pub fn add_source_with_id(&mut self, id: SourceFileId, name: &str, source: &str) {
        self.files
            .push(CachedSourceFile::new(SourceFile::with_id(id, name, source)));
    }

    /// Adds a source file with an explicit stable id and grammar environment.
    pub fn add_source_with_id_and_grammar(
        &mut self,
        id: SourceFileId,
        name: &str,
        source: &str,
        grammar_environment: GrammarEnvironmentSelection,
    ) {
        self.files
            .push(CachedSourceFile::new(SourceFile::with_id_and_grammar(
                id,
                name,
                source,
                grammar_environment,
            )));
    }

    /// Edits a source file's text while preserving its stable id and name.
    pub fn edit_source(&mut self, id: SourceFileId, source: &str) -> Option<()> {
        let file = self.file_mut(id)?;
        file.source.source = source.to_string();
        Some(())
    }

    /// Changes a source file's grammar environment while preserving its text.
    pub fn set_grammar_environment(
        &mut self,
        id: SourceFileId,
        grammar_environment: GrammarEnvironmentSelection,
    ) -> Option<()> {
        let file = self.file_mut(id)?;
        file.source.grammar_environment = grammar_environment;
        Some(())
    }

    /// Returns a source file by id.
    #[must_use]
    pub fn source(&self, id: SourceFileId) -> Option<&SourceFile> {
        self.files
            .iter()
            .find(|file| file.source.id == id)
            .map(|file| &file.source)
    }

    /// Compiles one source file through the incremental cache.
    pub fn compile(&mut self, id: SourceFileId, mode: RuntimeMode) -> Option<IncrementalUpdate> {
        let index = self.files.iter().position(|file| file.source.id == id)?;
        Some(self.compile_index(index, mode))
    }

    /// Edits and compiles one source file through the incremental cache.
    pub fn edit_and_compile(
        &mut self,
        id: SourceFileId,
        source: &str,
        mode: RuntimeMode,
    ) -> Option<IncrementalUpdate> {
        self.edit_source(id, source)?;
        self.compile(id, mode)
    }

    /// Changes a source file's grammar environment and recompiles it.
    pub fn set_grammar_environment_and_compile(
        &mut self,
        id: SourceFileId,
        grammar_environment: GrammarEnvironmentSelection,
        mode: RuntimeMode,
    ) -> Option<IncrementalUpdate> {
        self.set_grammar_environment(id, grammar_environment)?;
        self.compile(id, mode)
    }

    fn file_mut(&mut self, id: SourceFileId) -> Option<&mut CachedSourceFile> {
        self.files.iter_mut().find(|file| file.source.id == id)
    }

    fn compile_index(&mut self, index: usize, mode: RuntimeMode) -> IncrementalUpdate {
        let source = self.files[index].source.clone();
        let previous_artifacts = self.files[index].artifacts.clone();
        let previous_cache = self.files[index].cache.clone();
        let previous_source = previous_artifacts
            .as_ref()
            .map(|artifacts| artifacts.source.clone());
        let previous_inputs = previous_artifacts
            .as_ref()
            .map(|artifacts| (artifacts.typing.config, artifacts.codegen_policy));
        let artifacts = self.files[index].artifacts_for(
            &source,
            mode,
            self.grammar_registry,
            self.typing_config,
            self.codegen_policy,
            self.run_limits,
        );
        let diff = previous_artifacts
            .as_ref()
            .map(|before| CompilerSession::diff(before, &artifacts));
        let reports = cache_reports(
            previous_cache.as_ref(),
            diff.as_ref(),
            previous_source.as_ref(),
            previous_inputs,
            &artifacts,
        );
        let cache = ArtifactCache::from_update(&artifacts, &reports);
        let revision = self.files[index].revision.saturating_add(1);

        self.files[index].source = source.clone();
        self.files[index].artifacts = Some(artifacts.clone());
        self.files[index].cache = Some(cache);
        self.files[index].revision = revision;

        IncrementalUpdate {
            source,
            artifacts,
            diff,
            reports,
            revision,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CachedSourceFile {
    source: SourceFile,
    artifacts: Option<SessionArtifacts>,
    cache: Option<ArtifactCache>,
    revision: u64,
}

impl CachedSourceFile {
    const fn new(source: SourceFile) -> Self {
        Self {
            source,
            artifacts: None,
            cache: None,
            revision: 0,
        }
    }

    fn artifacts_for(
        &self,
        source: &SourceFile,
        mode: RuntimeMode,
        grammar_registry: GrammarFrontendRegistry,
        typing_config: typing::TypingConfig,
        codegen_policy: lower::CodegenPolicy,
        run_limits: RunLimits,
    ) -> SessionArtifacts {
        if let Some(previous) = &self.artifacts
            && previous.source == *source
            && previous.grammar_registry == grammar_registry
        {
            if previous.typing.config == typing_config
                && previous.codegen_policy == codegen_policy
                && previous.run_limits == run_limits
            {
                return artifacts_for_mode(previous, mode);
            }
            // Only session inputs changed: re-derive what depends on them
            // from the recorded artifacts instead of recompiling.
            let mut updated = previous.clone();
            // Code compiles the same under any limits; only a recorded run
            // of `main` depends on them.
            updated.set_run_limits(run_limits);
            if updated.typing.config != typing_config {
                updated = updated.with_typing_config(typing_config);
            }
            if updated.codegen_policy != codegen_policy {
                updated = updated.with_codegen_policy(codegen_policy);
            }
            return artifacts_for_mode(&updated, mode);
        }
        compile_file_with_grammar_registry(
            source,
            mode,
            grammar_registry,
            typing_config,
            codegen_policy,
            run_limits,
        )
    }
}

pub(super) fn artifacts_for_mode(
    previous: &SessionArtifacts,
    mode: RuntimeMode,
) -> SessionArtifacts {
    let mut artifacts = previous.clone();
    let mut timings = ArtifactTimingCollector::default();
    let (runtime_result, runtime_trace) = match mode {
        RuntimeMode::CompileOnly => (None, None),
        RuntimeMode::RunMain => (
            // Errors block running, and with it any recorded result.
            previous.runnable_tape().ok().and_then(|tape| {
                previous.runtime_result.clone().or_else(|| {
                    let (result, elapsed_nanos) = measure_elapsed(|| {
                        run_main(
                            &previous.sem,
                            &previous.host_registry,
                            tape,
                            previous.run_limits,
                        )
                    });
                    timings.record(QueryArtifact::RuntimeResult, elapsed_nanos);
                    Some(result)
                })
            }),
            None,
        ),
        RuntimeMode::RunMainTraced { detail } => {
            let ((result, trace), elapsed_nanos) = measure_elapsed(|| {
                previous.runnable_tape().ok().map_or((None, None), |tape| {
                    let (result, trace) = run_main_with_trace(
                        &previous.sem,
                        &previous.host_registry,
                        tape,
                        previous.run_limits,
                        Some(detail),
                    );
                    (Some(result), trace)
                })
            });
            timings.record(QueryArtifact::RuntimeResult, elapsed_nanos);
            (result, trace)
        }
    };
    artifacts.runtime_result = runtime_result;
    artifacts.runtime_trace = runtime_trace;
    artifacts.artifact_metrics = build_artifact_metrics(&artifacts, &timings);
    artifacts
}

/// Result of compiling one file through [`IncrementalCompilerSession`].
#[derive(Clone, Debug)]
pub struct IncrementalUpdate {
    /// Source file after this update.
    pub source: SourceFile,
    /// Current compilation artifacts.
    pub artifacts: SessionArtifacts,
    /// Semantic diff from the previous cached snapshot, if any.
    pub diff: Option<SessionDiff>,
    /// Cache report for every artifact known to this update's graph.
    pub reports: Vec<CacheArtifactReport>,
    /// Monotonic per-file session revision.
    pub revision: u64,
}

impl IncrementalUpdate {
    /// Returns dependency edges for this update's artifact graph.
    #[must_use]
    pub fn dependency_edges(&self) -> &[ArtifactEdge] {
        self.artifacts.invalidation.artifact_edges()
    }

    /// Returns stable artifact reports for this update.
    #[must_use]
    pub fn artifact_reports(&self) -> Vec<ArtifactReport> {
        self.artifacts.artifact_reports()
    }

    /// Dumps cache status, counters, and semantic edit impact.
    #[must_use]
    pub fn dump_cache_report(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "incremental report for {} ({}) revision {} grammar {}",
            self.source.name,
            self.source.id,
            self.revision,
            self.source.grammar_environment.as_str()
        );
        let _ = writeln!(out, "summary:");
        let _ = writeln!(out, "  reused {}", self.reused_count());
        let _ = writeln!(out, "  recomputed {}", self.recomputed_count());
        let _ = writeln!(out, "  invalidated {}", self.invalidated_count());
        let _ = writeln!(out, "  affected {}", self.affected_count());
        let _ = writeln!(out, "artifacts:");
        for report in &self.reports {
            let _ = writeln!(
                out,
                "  {:?}{} {} invalidated={} affected={} work={} ticks={} ns={}",
                report.action,
                if report.action == CacheAction::Reused {
                    "    "
                } else {
                    ""
                },
                artifact_label(report.artifact),
                report.invalidated,
                report.affected,
                report.metrics.work_units,
                report.metrics.elapsed_ticks,
                report.metrics.elapsed_nanos
            );
        }
        let _ = writeln!(out, "dependencies:");
        for edge in self.dependency_edges() {
            let _ = writeln!(
                out,
                "  {} <- {}",
                artifact_label(edge.dependent),
                artifact_label(edge.dependency)
            );
        }
        if let Some(diff) = &self.diff {
            out.push_str("diff:\n");
            out.push_str(&diff.dump());
        }
        out
    }

    /// Number of artifacts reused by this update.
    #[must_use]
    pub fn reused_count(&self) -> usize {
        self.reports
            .iter()
            .filter(|report| report.action == CacheAction::Reused)
            .count()
    }

    /// Number of artifacts recomputed by this update.
    #[must_use]
    pub fn recomputed_count(&self) -> usize {
        self.reports
            .iter()
            .filter(|report| report.action == CacheAction::Recomputed)
            .count()
    }

    /// Number of previously cached artifacts invalidated by this update.
    #[must_use]
    pub fn invalidated_count(&self) -> usize {
        self.reports
            .iter()
            .filter(|report| report.invalidated)
            .count()
    }

    /// Number of artifacts marked semantically affected by this update.
    #[must_use]
    pub fn affected_count(&self) -> usize {
        self.reports.iter().filter(|report| report.affected).count()
    }
}

/// Cache action for one artifact in an incremental update.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CacheAction {
    /// A previous cache entry was valid for this artifact.
    Reused,
    /// The artifact was produced for this update.
    Recomputed,
}

/// Per-artifact work counters and optional wall-clock timing.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ArtifactMetrics {
    /// Logical work units charged for the artifact action.
    pub work_units: u64,
    /// Logical elapsed ticks charged for the artifact action.
    pub elapsed_ticks: u64,
    /// Observed wall-clock duration in nanoseconds when `std` timing is enabled.
    ///
    /// Foundational `no_std` builds expose this field as `0`.
    pub elapsed_nanos: u64,
}

/// Stable artifact report with work and timing metrics.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ArtifactMetricsReport {
    /// Query artifact.
    pub artifact: QueryArtifact,
    /// Stable artifact key.
    pub key: ArtifactKey,
    /// Work and timing metrics for the artifact.
    pub metrics: ArtifactMetrics,
}

/// Cache status for one artifact.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CacheArtifactReport {
    /// Query artifact.
    pub artifact: QueryArtifact,
    /// Stable artifact key.
    pub key: ArtifactKey,
    /// Cache action.
    pub action: CacheAction,
    /// Whether a previous entry existed and was replaced.
    pub invalidated: bool,
    /// Whether semantic edit analysis marked this artifact affected.
    pub affected: bool,
    /// Deterministic counters for this artifact action.
    pub metrics: ArtifactMetrics,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ArtifactCache {
    entries: Vec<CachedArtifact>,
}

impl ArtifactCache {
    fn from_update(artifacts: &SessionArtifacts, reports: &[CacheArtifactReport]) -> Self {
        Self {
            entries: reports
                .iter()
                .map(|report| CachedArtifact {
                    artifact: report.artifact,
                    key: report.key,
                    fingerprint: artifact_fingerprint(report.artifact, artifacts),
                })
                .collect(),
        }
    }

    fn get(&self, key: ArtifactKey) -> Option<&CachedArtifact> {
        self.entries.iter().find(|entry| entry.key == key)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ArtifactTimingCollector {
    entries: Vec<(QueryArtifact, u64)>,
}

impl ArtifactTimingCollector {
    pub(super) fn record(&mut self, artifact: QueryArtifact, elapsed_nanos: u64) {
        self.entries.push((artifact, elapsed_nanos));
    }

    fn elapsed_nanos(&self, artifact: QueryArtifact) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find_map(|(entry, elapsed)| (*entry == artifact).then_some(*elapsed))
    }
}

pub(super) fn build_artifact_metrics(
    artifacts: &SessionArtifacts,
    timings: &ArtifactTimingCollector,
) -> Vec<ArtifactMetricEntry> {
    artifacts
        .artifact_reports()
        .into_iter()
        .map(|report| {
            let work_units = artifact_work_units(report.artifact, artifacts);
            let elapsed_nanos = timings.elapsed_nanos(report.artifact).unwrap_or_else(|| {
                let ((), elapsed_nanos) = measure_elapsed(|| {
                    let _ = artifact_fingerprint(report.artifact, artifacts);
                });
                elapsed_nanos
            });
            ArtifactMetricEntry {
                artifact: report.artifact,
                metrics: ArtifactMetrics {
                    work_units,
                    elapsed_ticks: 1,
                    elapsed_nanos,
                },
            }
        })
        .collect()
}

pub(super) fn cache_reports(
    previous: Option<&ArtifactCache>,
    diff: Option<&SessionDiff>,
    previous_source: Option<&SourceFile>,
    previous_inputs: Option<(typing::TypingConfig, lower::CodegenPolicy)>,
    artifacts: &SessionArtifacts,
) -> Vec<CacheArtifactReport> {
    // Session inputs reach only what the graph says depends on them.
    let mut input_affected = Vec::new();
    if let Some((typing_config, codegen_policy)) = previous_inputs {
        if typing_config != artifacts.typing.config {
            input_affected.extend(artifacts.invalidation.clone().typing_config_changed());
        }
        if codegen_policy != artifacts.codegen_policy {
            input_affected.extend(artifacts.invalidation.clone().codegen_policy_changed());
        }
    }
    let source_changed =
        previous_source.is_some_and(|source| source.source != artifacts.source.source);
    let grammar_changed = previous_source
        .is_some_and(|source| source.grammar_environment != artifacts.source.grammar_environment);
    let affected = diff.map_or(&[][..], |diff| diff.affected.as_slice());
    artifacts
        .artifact_reports()
        .into_iter()
        .map(|report| {
            let ((fingerprint, work_units), elapsed_nanos) = measure_elapsed(|| {
                (
                    artifact_fingerprint(report.artifact, artifacts),
                    artifact_work_units(report.artifact, artifacts),
                )
            });
            let previous = previous.and_then(|cache| cache.get(report.key));
            let forced_by_grammar = grammar_changed && artifact_depends_on_grammar(report.artifact);
            let action = if !forced_by_grammar
                && previous.is_some_and(|entry| entry.fingerprint == fingerprint)
            {
                CacheAction::Reused
            } else {
                CacheAction::Recomputed
            };
            let sem_affected = affected.iter().any(|item| item.key == report.key);
            let input_changed = input_affected.contains(&report.artifact);
            let affected = sem_affected || forced_by_grammar || input_changed;
            let invalidated = previous.is_some()
                && action == CacheAction::Recomputed
                && (source_changed || grammar_changed || sem_affected || input_changed);
            let metrics = match action {
                CacheAction::Reused => ArtifactMetrics::default(),
                CacheAction::Recomputed => ArtifactMetrics {
                    work_units,
                    elapsed_ticks: 1,
                    elapsed_nanos,
                },
            };
            CacheArtifactReport {
                artifact: report.artifact,
                key: report.key,
                action,
                invalidated,
                affected,
                metrics,
            }
        })
        .collect()
}

pub(super) fn artifact_depends_on_grammar(artifact: QueryArtifact) -> bool {
    !matches!(
        artifact,
        QueryArtifact::Source | QueryArtifact::TypingConfig | QueryArtifact::CodegenPolicy
    )
}

pub(super) fn artifact_fingerprint(
    artifact: QueryArtifact,
    artifacts: &SessionArtifacts,
) -> ArtifactFingerprint {
    let mut builder = StableIdBuilder::new(0x4341_4952_4e5f_4341);
    builder.mix_u64(artifact.key(artifacts.source.id).raw());
    match artifact {
        QueryArtifact::Source | QueryArtifact::Parse => {
            builder.mix_str(&artifacts.source.source);
        }
        QueryArtifact::EnvironmentResolution => {
            builder.mix_str(&artifacts.grammar_parse.environment.name);
            builder.mix_u64(artifacts.grammar_parse.environment.id.raw());
        }
        QueryArtifact::GrammarStack => {
            for grammar in &artifacts.grammar_parse.grammar_stack.grammars {
                builder.mix_u64(grammar.raw());
            }
        }
        QueryArtifact::GrammarParse => {
            builder.mix_str(&dump_parse_trace(&artifacts.grammar_parse));
            builder.mix_str(&artifacts.source.source);
        }
        QueryArtifact::Ast => {
            builder.mix_str(&dump_ast(&artifacts.ast));
        }
        QueryArtifact::Bind => {
            builder.mix_str(&dump_sem(&artifacts.sem));
        }
        QueryArtifact::Diagnostics => {
            mix_diagnostics(&mut builder, &artifacts.diagnostics);
        }
        QueryArtifact::MethodLookup(method) => {
            builder.mix_str(&fingerprint_method_lookup(&artifacts.sem, method));
        }
        QueryArtifact::MethodLowering(method) | QueryArtifact::MethodTape(method) => {
            builder.mix_str(&fingerprint_method_body(&artifacts.sem, method));
            for record in method_check_codegen(artifacts, method) {
                builder.mix_str(&format!(
                    "{} {} {}",
                    record.owner,
                    record.site,
                    record.codegen.as_str()
                ));
            }
        }
        QueryArtifact::GenericDispatcher(generic) => {
            builder.mix_str(&fingerprint_dispatcher(&artifacts.sem, generic));
        }
        QueryArtifact::LoweredModule => {
            builder.mix_str(&fingerprint_lowered(artifacts));
        }
        QueryArtifact::TapeProgram => {
            builder.mix_str(&artifacts.dump_stage(DumpStage::Tape));
        }
        QueryArtifact::RuntimeResult => {
            builder.mix_str(&format!("{:?}", artifacts.runtime_result));
        }
        QueryArtifact::TypingConfig => {
            builder.mix_str(&format!("{:?}", artifacts.typing.config));
        }
        QueryArtifact::DefinitionTyping(definition) => {
            // Spans are left out so edits elsewhere in the file that only
            // shift offsets keep this definition's typing reusable.
            if let Some(typed) = artifacts
                .typing
                .definitions
                .iter()
                .find(|typed| typed.definition == definition)
            {
                for decision in &typed.decisions {
                    builder.mix_str(&format!(
                        "{} {} {} {} {:?} {:?} {:?} {:?} {:?}",
                        decision.site,
                        decision.check.as_str(),
                        decision.verdict.as_str(),
                        decision.rule.as_str(),
                        decision.expected,
                        decision.actual,
                        decision.because,
                        decision.assumes,
                        decision.selected_method
                    ));
                }
                for reason in &typed.reasons {
                    builder.mix_str(&format!(
                        "{:?} {:?} {:?}",
                        reason.kind, reason.ty, reason.from
                    ));
                }
                for fact in &typed.bindings {
                    builder.mix_str(&format!("{:?} {:?}", fact.binding, fact.reason));
                }
                for read in &typed.uses {
                    builder.mix_str(&format!("{:?} {:?}", read.binding, read.reason));
                }
                builder.mix_str(&format!("{:?}", typed.result));
            }
        }
        QueryArtifact::DefinitionSem(definition) => {
            builder.mix_str(&definition_sem_fingerprint(&artifacts.sem, definition));
        }
        QueryArtifact::Contract(definition) => {
            builder.mix_str(&contract_fingerprint(&artifacts.sem, definition));
        }
        QueryArtifact::MethodTable(generic) => {
            builder.mix_str(&method_table_fingerprint(&artifacts.sem, generic));
        }
        QueryArtifact::ClassCone(class) => {
            builder.mix_str(&class_cone_fingerprint(&artifacts.sem, class));
        }
        QueryArtifact::CodegenPolicy => {
            builder.mix_str(artifacts.codegen_policy.as_str());
        }
        QueryArtifact::Strictness(definition) => {
            builder.mix_str(&strictness_fingerprint(&artifacts.sem, definition));
        }
        QueryArtifact::Typing => {
            builder.mix_str(&format!(
                "{:?} {:?}",
                artifacts.typing.status, artifacts.typing.config
            ));
            for typed in &artifacts.typing.definitions {
                builder.mix_u64(typed.definition.raw());
                builder.mix_u64(
                    artifact_fingerprint(
                        QueryArtifact::DefinitionTyping(typed.definition),
                        artifacts,
                    )
                    .0,
                );
            }
            mix_diagnostics(&mut builder, &artifacts.typing.diagnostics);
        }
    }
    ArtifactFingerprint(builder.finish())
}

pub(super) fn mix_diagnostics(builder: &mut StableIdBuilder, diagnostics: &[Diagnostic]) {
    builder.mix_u64(u64::try_from(diagnostics.len()).unwrap_or(u64::MAX));
    for diagnostic in diagnostics {
        builder.mix_str(diagnostic.code.as_str());
        builder.mix_str(diagnostic.severity.as_str());
        builder.mix_u64(u64::try_from(diagnostic.span.start).unwrap_or(u64::MAX));
        builder.mix_u64(u64::try_from(diagnostic.span.end).unwrap_or(u64::MAX));
        mix_diagnostic_args(builder, &diagnostic.args);
        builder.mix_u64(u64::try_from(diagnostic.labels.len()).unwrap_or(u64::MAX));
        for label in &diagnostic.labels {
            builder.mix_u64(u64::try_from(label.span.start).unwrap_or(u64::MAX));
            builder.mix_u64(u64::try_from(label.span.end).unwrap_or(u64::MAX));
            builder.mix_str(match label.style {
                DiagnosticLabelStyle::Primary => "primary",
                DiagnosticLabelStyle::Secondary => "secondary",
            });
            builder.mix_u64(u64::from(label.message.is_some()));
            if let Some(message) = &label.message {
                mix_message(builder, message);
            }
        }
        builder.mix_u64(u64::try_from(diagnostic.notes.len()).unwrap_or(u64::MAX));
        for note in &diagnostic.notes {
            mix_message(builder, &note.message);
        }
    }
}

fn mix_message(builder: &mut StableIdBuilder, message: &DiagnosticMessage) {
    builder.mix_str(message.id);
    mix_diagnostic_args(builder, &message.args);
}

fn mix_diagnostic_args(builder: &mut StableIdBuilder, args: &[DiagnosticArg]) {
    builder.mix_u64(u64::try_from(args.len()).unwrap_or(u64::MAX));
    for arg in args {
        builder.mix_str(&arg.name);
        mix_diagnostic_value(builder, &arg.value);
    }
}

fn mix_diagnostic_value(builder: &mut StableIdBuilder, value: &DiagnosticArgValue) {
    match value {
        DiagnosticArgValue::Text(text) => {
            builder.mix_str("text");
            builder.mix_str(text);
        }
        DiagnosticArgValue::Id(id) => {
            builder.mix_str("id");
            builder.mix_str(id);
        }
        DiagnosticArgValue::Number(n) => {
            builder.mix_str("number");
            builder.mix_u64(n.cast_unsigned());
        }
        DiagnosticArgValue::Unsigned(n) => {
            builder.mix_str("unsigned");
            builder.mix_u64(*n);
        }
        DiagnosticArgValue::Message(message) => {
            builder.mix_str("message");
            mix_message(builder, message);
        }
        DiagnosticArgValue::Alternatives(items) => {
            builder.mix_str("alternatives");
            builder.mix_u64(u64::try_from(items.len()).unwrap_or(u64::MAX));
            for item in items {
                mix_diagnostic_value(builder, item);
            }
        }
    }
}

pub(super) fn fingerprint_method_lookup(module: &sem::Module, method: DefinitionId) -> String {
    let Some(method) = module.methods.iter().find(|item| item.definition == method) else {
        return "missing-method".into();
    };
    let generic = module
        .generics
        .get(method.generic.0 as usize)
        .map_or(0, |generic| generic.definition.raw());
    let specializers = method
        .specializers
        .iter()
        .map(|specializer| {
            specializer.map_or(0, |class| {
                module
                    .classes
                    .get(class.0 as usize)
                    .map_or(0, |class| class.definition.raw())
            })
        })
        .map(|definition| definition.to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "method-lookup:{}:{}:{}",
        method.definition.raw(),
        generic,
        specializers
    )
}

/// The checks typing facts changed in `method`'s lowered body: its own, and
/// those of the constants whose values it lowers inline.
pub(super) fn method_check_codegen(
    artifacts: &SessionArtifacts,
    method: DefinitionId,
) -> Vec<lower::CheckCodegenRecord> {
    let Some(lowered) = &artifacts.lowered else {
        return Vec::new();
    };
    if lowered.check_codegen.is_empty() {
        return Vec::new();
    }
    let mut owners = alloc::vec![method];
    owners.extend(crate::incremental::constants_read(
        &artifacts.sem,
        &artifacts.typing,
        method,
    ));
    lowered
        .check_codegen
        .iter()
        .filter(|record| owners.contains(&record.owner))
        .copied()
        .collect()
}

pub(super) fn fingerprint_method_body(module: &sem::Module, method: DefinitionId) -> String {
    let Some(method) = module.methods.iter().find(|item| item.definition == method) else {
        return "missing-method-body".into();
    };
    let mut out = fingerprint_method_lookup(module, method.definition);
    out.push(':');
    out.push_str(&fingerprint_sem_block(module, &method.body));
    out
}

pub(super) fn fingerprint_dispatcher(module: &sem::Module, generic: DefinitionId) -> String {
    let Some(generic) = module
        .generics
        .iter()
        .find(|item| item.definition == generic)
    else {
        return "missing-dispatcher".into();
    };
    let mut out = format!(
        "dispatcher:{}:{}:{}:{}:{}:",
        generic.definition.raw(),
        generic.name,
        generic.arity,
        generic
            .param_kinds
            .iter()
            .map(|kind| kind.map_or_else(
                || "untyped".into(),
                |kind| sem_kind_fingerprint(module, kind)
            ))
            .collect::<Vec<_>>()
            .join(","),
        sem_kind_list_fingerprint(module, &generic.result_kinds)
    );
    let mut methods: Vec<_> = module
        .methods
        .iter()
        .filter(|method| method.generic == generic.id)
        .collect();
    methods.sort_by(|left, right| {
        module
            .class_depth(right.specializer)
            .cmp(&module.class_depth(left.specializer))
            .then_with(|| left.id.0.cmp(&right.id.0))
    });
    for method in methods {
        let _ = write!(out, "{}:", method.definition.raw());
        for specializer in &method.specializers {
            match specializer {
                Some(class) => {
                    let definition = module
                        .classes
                        .get(class.0 as usize)
                        .map_or(0, |class| class.definition.raw());
                    let _ = write!(out, "{definition}");
                }
                None => out.push_str("object"),
            }
            out.push(',');
        }
        out.push('[');
        for class in &module.classes {
            let tuple =
                core::iter::repeat_n(class.id, method.specializers.len()).collect::<Vec<_>>();
            if module.method_applies_to_classes(method, &tuple) {
                let _ = write!(out, "{},", class.definition.raw());
            }
        }
        let _ = write!(out, "];");
    }
    out
}

pub(super) fn fingerprint_lowered(artifacts: &SessionArtifacts) -> String {
    let Some(lowered) = &artifacts.lowered else {
        return format!("{:?}", artifacts.lower_error);
    };
    let mut out = strip_span_comments(&lowered.dump());
    for record in &lowered.check_codegen {
        let _ = writeln!(
            out,
            "codegen {} {} {}",
            record.owner,
            record.site,
            record.codegen.as_str()
        );
    }
    out
}

pub(super) fn strip_span_comments(input: &str) -> String {
    let mut out = String::new();
    for line in input.lines() {
        if let Some((prefix, _)) = line.split_once(" ; span ") {
            out.push_str(prefix);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

pub(super) fn artifact_work_units(artifact: QueryArtifact, artifacts: &SessionArtifacts) -> u64 {
    match artifact {
        QueryArtifact::Source => usize_to_u64(artifacts.source.source.len()),
        QueryArtifact::EnvironmentResolution => 1,
        QueryArtifact::GrammarStack => {
            usize_to_u64(artifacts.grammar_parse.grammar_stack.grammars.len())
        }
        QueryArtifact::GrammarParse => {
            usize_to_u64(dump_parse_trace(&artifacts.grammar_parse).len())
                .saturating_add(usize_to_u64(artifacts.syntax.tokens.len()))
        }
        QueryArtifact::Parse => usize_to_u64(artifacts.source.source.len())
            .saturating_add(usize_to_u64(artifacts.syntax.tokens.len())),
        QueryArtifact::Ast => usize_to_u64(dump_ast(&artifacts.ast).len()),
        QueryArtifact::Bind => usize_to_u64(dump_sem(&artifacts.sem).len()),
        QueryArtifact::Diagnostics => artifacts
            .diagnostics
            .iter()
            .map(|diagnostic| {
                usize_to_u64(diagnostic.code.as_str().len())
                    .saturating_add(usize_to_u64(diagnostic.args.len()))
                    .saturating_add(usize_to_u64(diagnostic.labels.len()))
                    .saturating_add(1)
            })
            .sum(),
        QueryArtifact::MethodLookup(method) => {
            usize_to_u64(fingerprint_method_lookup(&artifacts.sem, method).len())
        }
        QueryArtifact::MethodLowering(method) | QueryArtifact::MethodTape(method) => {
            usize_to_u64(fingerprint_method_body(&artifacts.sem, method).len())
        }
        QueryArtifact::GenericDispatcher(generic) => {
            usize_to_u64(fingerprint_dispatcher(&artifacts.sem, generic).len())
        }
        QueryArtifact::LoweredModule => artifacts.lowered.as_ref().map_or(1, |lowered| {
            usize_to_u64(lowered.functions.len()).saturating_add(
                lowered
                    .functions
                    .iter()
                    .map(|function| usize_to_u64(function.instructions.len()))
                    .sum(),
            )
        }),
        QueryArtifact::TapeProgram => usize_to_u64(artifacts.dump_stage(DumpStage::Tape).len()),
        QueryArtifact::RuntimeResult | QueryArtifact::TypingConfig => 1,
        QueryArtifact::DefinitionTyping(definition) => artifacts
            .typing
            .definitions
            .iter()
            .find(|typed| typed.definition == definition)
            .map_or(1, |typed| {
                usize_to_u64(typed.decisions.len()).saturating_add(1)
            }),
        QueryArtifact::Typing => usize_to_u64(artifacts.typing.definitions.len())
            .saturating_add(usize_to_u64(artifacts.typing.diagnostics.len())),
        QueryArtifact::DefinitionSem(definition) => {
            usize_to_u64(definition_sem_fingerprint(&artifacts.sem, definition).len())
        }
        QueryArtifact::Contract(definition) => {
            usize_to_u64(contract_fingerprint(&artifacts.sem, definition).len())
        }
        QueryArtifact::MethodTable(generic) => artifacts
            .sem
            .generics
            .iter()
            .find(|item| item.definition == generic)
            .map_or(1, |generic| {
                usize_to_u64(
                    artifacts
                        .sem
                        .methods
                        .iter()
                        .filter(|method| method.generic == generic.id)
                        .count(),
                )
                .saturating_add(1)
            }),
        QueryArtifact::ClassCone(class) => artifacts
            .sem
            .classes
            .iter()
            .find(|item| item.definition == class)
            .map_or(1, |class| {
                usize_to_u64(class_cone(&artifacts.sem, class.id).len()).saturating_add(1)
            }),
        QueryArtifact::CodegenPolicy | QueryArtifact::Strictness(_) => 1,
    }
}

pub(super) fn usize_to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[cfg(feature = "std")]
pub(super) fn measure_elapsed<T>(work: impl FnOnce() -> T) -> (T, u64) {
    let start = std::time::Instant::now();
    let value = work();
    (value, duration_nanos_u64(start.elapsed()))
}

#[cfg(not(feature = "std"))]
pub(super) fn measure_elapsed<T>(work: impl FnOnce() -> T) -> (T, u64) {
    (work(), 0)
}

#[cfg(feature = "std")]
pub(super) fn duration_nanos_u64(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

pub(super) fn value_class_fingerprint(
    module: &sem::Module,
    label: &str,
    class: sem::ClassId,
) -> String {
    module.classes.get(class.0 as usize).map_or_else(
        || format!("{label}#{}", class.0),
        |class| format!("{label}#{}", class.definition.raw()),
    )
}

pub(super) fn sem_kind_fingerprint(module: &sem::Module, kind: sem::ValueKind) -> String {
    match kind {
        sem::ValueKind::Any | sem::ValueKind::Union(_) => "object-top".into(),
        sem::ValueKind::I64 => "integer".into(),
        sem::ValueKind::F64 => "float".into(),
        sem::ValueKind::I32 => "i32".into(),
        sem::ValueKind::U32 => "u32".into(),
        sem::ValueKind::F32 => "single-float".into(),
        sem::ValueKind::Bool => "boolean".into(),
        sem::ValueKind::Char => "character".into(),
        sem::ValueKind::Position => "string-position".into(),
        sem::ValueKind::Callable => "callable".into(),
        sem::ValueKind::String(class) => value_class_fingerprint(module, "string", class),
        sem::ValueKind::Symbol(class) => value_class_fingerprint(module, "symbol", class),
        sem::ValueKind::Vector(class) => value_class_fingerprint(module, "vector", class),
        sem::ValueKind::Object(class) => module.classes.get(class.0 as usize).map_or_else(
            || format!("class#{}", class.0),
            |class| format!("object#{}", class.definition.raw()),
        ),
        sem::ValueKind::ClassObject(class) => module.classes.get(class.0 as usize).map_or_else(
            || format!("class-object#{}", class.0),
            |class| format!("class-object#{}", class.definition.raw()),
        ),
        sem::ValueKind::GenericFunctionObject(generic) => {
            module.generics.get(generic.0 as usize).map_or_else(
                || format!("generic-function-object#{}", generic.0),
                |generic| format!("generic-function-object#{}", generic.definition.raw()),
            )
        }
        sem::ValueKind::MethodObject(method) => module.methods.get(method.0 as usize).map_or_else(
            || format!("method-object#{}", method.0),
            |method| format!("method-object#{}", method.definition.raw()),
        ),
        sem::ValueKind::SlotDescriptorObject { class, slot } => module
            .classes
            .get(class.0 as usize)
            .and_then(|class| class.effective_slots.get(slot.0 as usize))
            .map_or_else(
                || format!("slot-descriptor#{}.{}", class.0, slot.0),
                |slot| format!("slot-descriptor#{}", slot.definition.raw()),
            ),
        sem::ValueKind::KnownCallable(callable) => sem_callable_fingerprint(module, callable),
        sem::ValueKind::Error => "error".into(),
    }
}

/// A callable signature's fingerprint: its parameters' and results' kinds,
/// with the signatures and ranges they carry, and its keywords.
pub(super) fn sem_signature_fingerprint(
    module: &sem::Module,
    signature: &sem::CallableSignature,
) -> String {
    let values = |kinds: &[sem::ValueKind],
                  sigs: &[Option<sem::CallableSignature>],
                  ranges: &[Option<interloko_model::types::IntRange>]| {
        kinds
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let mut value = sem_kind_fingerprint(module, *kind);
                if let Some(signature) = sigs.get(index).and_then(Option::as_ref) {
                    let _ = write!(value, "{}", sem_signature_fingerprint(module, signature));
                }
                if let Some(range) = ranges.get(index).copied().flatten() {
                    let _ = write!(value, "{range:?}");
                }
                value
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let keywords = signature
        .keywords
        .iter()
        .map(|keyword| {
            format!(
                "{}:{}",
                keyword.name,
                sem_kind_fingerprint(module, keyword.kind)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "callable({};{})=>({})",
        values(
            &signature.params,
            &signature.param_sigs,
            &signature.param_ranges
        ),
        keywords,
        values(
            &signature.results,
            &signature.result_sigs,
            &signature.result_ranges
        )
    )
}

pub(super) fn sem_kind_list_fingerprint(module: &sem::Module, kinds: &[sem::ValueKind]) -> String {
    match kinds {
        [] => "()".into(),
        [kind] => sem_kind_fingerprint(module, *kind),
        _ => {
            let kinds = kinds
                .iter()
                .map(|kind| sem_kind_fingerprint(module, *kind))
                .collect::<Vec<_>>()
                .join(",");
            format!("({kinds})")
        }
    }
}

pub(super) fn sem_callable_fingerprint(
    module: &sem::Module,
    callable: sem::KnownCallable,
) -> String {
    match callable {
        sem::KnownCallable::DirectFunction(function) => {
            module.functions.get(function.0 as usize).map_or_else(
                || format!("function#{}", function.0),
                |function| format!("function#{}", function.definition.raw()),
            )
        }
        sem::KnownCallable::GenericFunction(generic) => {
            module.generics.get(generic.0 as usize).map_or_else(
                || format!("generic#{}", generic.0),
                |generic| format!("generic#{}", generic.definition.raw()),
            )
        }
    }
}

pub(super) fn diff_artifacts(before: &SessionArtifacts, after: &SessionArtifacts) -> SessionDiff {
    let before_defs = definitions(&before.sem);
    let after_defs = definitions(&after.sem);
    let mut preserved = Vec::new();
    let mut changed = Vec::new();

    for before in &before_defs {
        if let Some(after) = after_defs
            .iter()
            .find(|candidate| candidate.report.id == before.report.id)
        {
            if before.fingerprint == after.fingerprint {
                preserved.push(after.report.clone());
            } else {
                changed.push(DefinitionChange {
                    definition: after.report.clone(),
                    change: DefinitionChangeKind::Modified,
                });
            }
        } else {
            changed.push(DefinitionChange {
                definition: before.report.clone(),
                change: DefinitionChangeKind::Removed,
            });
        }
    }
    for after in &after_defs {
        if !before_defs
            .iter()
            .any(|candidate| candidate.report.id == after.report.id)
        {
            changed.push(DefinitionChange {
                definition: after.report.clone(),
                change: DefinitionChangeKind::Added,
            });
        }
    }

    let affected = affected_artifacts(before, after, &changed);

    SessionDiff {
        preserved,
        changed,
        affected,
    }
}

/// Query artifacts an edit from `before` to `after` affects.
///
/// When every change is to a function, method, generic, or constant that
/// both versions typed, the drain starts at those definitions' sem output and
/// stops at each contract, method table, and class cone whose value the edit
/// left unchanged. Anything else invalidates from the source.
pub(super) fn affected_artifacts(
    before: &SessionArtifacts,
    after: &SessionArtifacts,
    changed: &[DefinitionChange],
) -> Vec<ArtifactReport> {
    if changed.is_empty() {
        return Vec::new();
    }
    let mut graph = after.invalidation.clone();
    let artifacts = match definition_edit_roots(before, after, changed) {
        Some(roots) => graph.changed_with_cutoff(&roots, |artifact| {
            artifact_fingerprint(artifact, before) == artifact_fingerprint(artifact, after)
        }),
        None => graph.source_changed(),
    };
    let mut reports = Vec::new();
    for artifact in artifacts {
        let key = graph.key_for(artifact);
        if reports
            .iter()
            .all(|report: &ArtifactReport| report.key != key)
        {
            reports.push(ArtifactReport { artifact, key });
        }
    }
    reports
}

/// The [`QueryArtifact::DefinitionSem`] roots of a definition-local edit, or
/// `None` when the edit is not one: a class, slot, or removal changed, or
/// either version's typing did not run, so the graph lacks the edges a
/// definition-local drain relies on.
pub(super) fn definition_edit_roots(
    before: &SessionArtifacts,
    after: &SessionArtifacts,
    changed: &[DefinitionChange],
) -> Option<Vec<QueryArtifact>> {
    let typed =
        |artifacts: &SessionArtifacts| artifacts.typing.status == typing::TypingStatus::Checked;
    if !typed(before) || !typed(after) {
        return None;
    }
    let mut roots = Vec::new();
    for change in changed {
        let local = matches!(
            change.definition.kind,
            DefinitionKind::Function
                | DefinitionKind::Method
                | DefinitionKind::Generic
                | DefinitionKind::Constant
        );
        if !local || change.change == DefinitionChangeKind::Removed {
            return None;
        }
        let id = change.definition.id;
        // An edit that only toggles `strict` leaves the sem output alone
        // and changes only how typing reports.
        let same = |fingerprint: fn(&sem::Module, DefinitionId) -> String| {
            change.change == DefinitionChangeKind::Modified
                && fingerprint(&before.sem, id) == fingerprint(&after.sem, id)
        };
        if !same(definition_sem_fingerprint) {
            roots.push(QueryArtifact::DefinitionSem(id));
        }
        if !same(strictness_fingerprint) {
            roots.push(QueryArtifact::Strictness(id));
        }
    }
    Some(roots)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DefinitionFingerprint {
    report: DefinitionReport,
    fingerprint: String,
}

pub(super) fn definitions(module: &sem::Module) -> Vec<DefinitionFingerprint> {
    let mut definitions = Vec::new();
    for class in &module.classes {
        definitions.push(DefinitionFingerprint {
            report: DefinitionReport {
                id: class.definition,
                kind: DefinitionKind::Class,
                name: class.name.clone(),
            },
            fingerprint: format!(
                "class:{}:{}:{}:super={}:direct={}:effective={}",
                class.name,
                sem_class_origin_label(class.origin),
                sem_class_sealing_label(class),
                sem_superclass_label(module, class.superclass),
                class
                    .direct_slots
                    .iter()
                    .map(|slot| format!(
                        "{}={}{}:{}:accessor={}:{}:{}:{}:{}:{}",
                        slot.name,
                        sem_kind_fingerprint(module, slot.kind),
                        range_fingerprint(slot.range),
                        sem_slot_origin_label(slot.origin),
                        slot.accessor.definition.raw(),
                        slot.init_keyword,
                        slot.required_init_keyword,
                        slot_init_fingerprint(module, slot),
                        sem_slot_allocation_label(slot.allocation),
                        sem_slot_mutability_label(slot.mutability)
                    ))
                    .collect::<Vec<_>>()
                    .join(","),
                class
                    .effective_slots
                    .iter()
                    .map(|slot| format!(
                        "{}={}{}:{}:source=c{}.s{}:accessor={}:{}:{}:{}:{}:{}",
                        slot.name,
                        sem_kind_fingerprint(module, slot.kind),
                        range_fingerprint(slot.range),
                        sem_slot_origin_label(slot.origin),
                        slot.source_class.0,
                        slot.source_slot.0,
                        slot.accessor.definition.raw(),
                        slot.init_keyword,
                        slot.required_init_keyword,
                        effective_slot_init_fingerprint(module, slot),
                        sem_slot_allocation_label(slot.allocation),
                        sem_slot_mutability_label(slot.mutability)
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        });
        for slot in &class.direct_slots {
            definitions.push(DefinitionFingerprint {
                report: DefinitionReport {
                    id: slot.definition,
                    kind: DefinitionKind::Slot,
                    name: format!("{}.{}", class.name, slot.name),
                },
                fingerprint: format!(
                    "slot:{}:{}:{}{}:{}:accessor={}:{}:{}:{}:{}:{}",
                    class.name,
                    slot.name,
                    sem_kind_fingerprint(module, slot.kind),
                    range_fingerprint(slot.range),
                    sem_slot_origin_label(slot.origin),
                    slot.accessor.definition.raw(),
                    slot.init_keyword,
                    slot.required_init_keyword,
                    slot_init_fingerprint(module, slot),
                    sem_slot_allocation_label(slot.allocation),
                    sem_slot_mutability_label(slot.mutability)
                ),
            });
        }
    }
    for generic in &module.generics {
        definitions.push(DefinitionFingerprint {
            report: DefinitionReport {
                id: generic.definition,
                kind: DefinitionKind::Generic,
                name: generic.name.clone(),
            },
            fingerprint: format!(
                "{}{}",
                generic_definition_fingerprint(module, generic),
                strict_label(generic.strict)
            ),
        });
    }
    for method in &module.methods {
        definitions.push(DefinitionFingerprint {
            report: DefinitionReport {
                id: method.definition,
                kind: DefinitionKind::Method,
                name: method_definition_name(module, method),
            },
            fingerprint: format!(
                "{}{}",
                method_definition_fingerprint(module, method),
                strict_label(method.strict)
            ),
        });
    }
    for function in &module.functions {
        definitions.push(DefinitionFingerprint {
            report: DefinitionReport {
                id: function.definition,
                kind: DefinitionKind::Function,
                name: function.name.clone(),
            },
            fingerprint: format!(
                "{}{}",
                function_definition_fingerprint(module, function),
                strict_label(function.strict)
            ),
        });
    }
    for constant in &module.constants {
        definitions.push(DefinitionFingerprint {
            report: DefinitionReport {
                id: constant.definition,
                kind: DefinitionKind::Constant,
                name: constant.name.clone(),
            },
            fingerprint: format!(
                "{}{}",
                constant_definition_fingerprint(module, constant),
                strict_label(constant.strict)
            ),
        });
    }
    definitions
}

/// Fingerprint of whether a definition declares itself strict, the value
/// of [`QueryArtifact::Strictness`]: its own adjective, and for a method
/// its generic's. The session's strict scope is the typing configuration's.
pub(super) fn strictness_fingerprint(module: &sem::Module, definition: DefinitionId) -> String {
    let declared = module
        .functions
        .iter()
        .find(|function| function.definition == definition)
        .map(|function| function.strict)
        .or_else(|| {
            module
                .generics
                .iter()
                .find(|generic| generic.definition == definition)
                .map(|generic| generic.strict)
        })
        .or_else(|| {
            module
                .constants
                .iter()
                .find(|constant| constant.definition == definition)
                .map(|constant| constant.strict)
        });
    if let Some(declared) = declared {
        return format!("strict={declared}");
    }
    module
        .methods
        .iter()
        .find(|method| method.definition == definition)
        .map_or_else(
            || "missing-definition".into(),
            |method| {
                let generic = module
                    .generics
                    .get(method.generic.0 as usize)
                    .is_some_and(|generic| generic.strict);
                format!("strict={} generic-strict={generic}", method.strict)
            },
        )
}

/// Fingerprint of one definition's sem output, the value of
/// [`QueryArtifact::DefinitionSem`]. Spans are left out.
pub(super) fn definition_sem_fingerprint(module: &sem::Module, definition: DefinitionId) -> String {
    if let Some(generic) = module
        .generics
        .iter()
        .find(|generic| generic.definition == definition)
    {
        return generic_definition_fingerprint(module, generic);
    }
    if let Some(method) = module
        .methods
        .iter()
        .find(|method| method.definition == definition)
    {
        return method_definition_fingerprint(module, method);
    }
    if let Some(function) = module
        .functions
        .iter()
        .find(|function| function.definition == definition)
    {
        return function_definition_fingerprint(module, function);
    }
    if let Some(constant) = module
        .constants
        .iter()
        .find(|constant| constant.definition == definition)
    {
        return constant_definition_fingerprint(module, constant);
    }
    // A slot's default, typed as the slot.
    module
        .classes
        .iter()
        .flat_map(|class| &class.direct_slots)
        .find(|slot| slot.definition == definition)
        .map_or_else(
            || "missing-definition".into(),
            |slot| format!("slot-default:{}", slot_init_fingerprint(module, slot)),
        )
}

/// A generic's declaration and its contract, whose open results binding
/// infers from the methods.
pub(super) fn generic_definition_fingerprint(
    module: &sem::Module,
    generic: &sem::GenericFunction,
) -> String {
    format!(
        "generic:{}:{}:{}:{}:{}:contract={:?}",
        generic.name,
        generic.sealing.as_str(),
        generic
            .param_kinds
            .iter()
            .map(|kind| kind.map_or_else(
                || "untyped".into(),
                |kind| sem_kind_fingerprint(module, kind)
            ))
            .collect::<Vec<_>>()
            .join(","),
        generic.return_annotation.as_ref().map_or_else(
            || "inferred".into(),
            |kinds| sem_kind_list_fingerprint(module, kinds)
        ),
        generic.arity,
        module.generic_contract(generic)
    )
}

pub(super) fn method_definition_name(module: &sem::Module, method: &sem::Method) -> String {
    let generic = module
        .generics
        .get(method.generic.0 as usize)
        .map_or("?", |generic| generic.name.as_str());
    let specializers = sem_specializer_vector_label(module, &method.specializers);
    format!("{generic}{specializers}")
}

pub(super) fn method_definition_fingerprint(module: &sem::Module, method: &sem::Method) -> String {
    let generic = module
        .generics
        .get(method.generic.0 as usize)
        .map_or("?", |generic| generic.name.as_str());
    let specializers = sem_specializer_vector_label(module, &method.specializers);
    // A method assumes its generic's parameter ranges and checks its result
    // ranges, which may be its generic's rather than its own source's.
    let ranges = method
        .params
        .iter()
        .map(|param| {
            range_fingerprint(
                method
                    .locals
                    .get(param.0 as usize)
                    .and_then(|local| local.range),
            )
        })
        .chain(method.result_ranges.iter().copied().map(range_fingerprint))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "method:{generic}:{specializers}:{}:ranges={ranges}:{}",
        method.return_annotation.as_ref().map_or_else(
            || "inferred".into(),
            |kinds| sem_kind_list_fingerprint(module, kinds)
        ),
        fingerprint_sem_block(module, &method.body)
    )
}

/// A declared limited range as it shows in a fingerprint: empty for none.
pub(super) fn range_fingerprint(range: Option<interloko_model::types::IntRange>) -> String {
    range.map_or_else(String::new, |range| {
        format!("@{}", sem::limited_type_name(range))
    })
}

/// A function's signature, body, and contract, whose open results binding
/// infers from the body.
pub(super) fn function_definition_fingerprint(
    module: &sem::Module,
    function: &sem::Function,
) -> String {
    format!(
        "function:{}:{}:{}:{}:{}:contract={:?}",
        function.name,
        function.params.len(),
        function
            .param_kinds
            .iter()
            .map(|kind| sem_kind_fingerprint(module, *kind))
            .collect::<Vec<_>>()
            .join(","),
        function.return_annotation.as_ref().map_or_else(
            || "inferred".into(),
            |kinds| sem_kind_list_fingerprint(module, kinds)
        ),
        fingerprint_sem_block(module, &function.body),
        module.function_contract(function)
    )
}

pub(super) fn constant_definition_fingerprint(
    module: &sem::Module,
    constant: &sem::Constant,
) -> String {
    let mut out = format!(
        "constant:{}:{}:{:?}:",
        constant.name,
        sem_kind_fingerprint(module, constant.result_kind),
        constant.callable_signature
    );
    fingerprint_sem_expr(module, &constant.value, &mut out);
    out
}

/// Fingerprint of one definition's contract, the value of
/// [`QueryArtifact::Contract`].
pub(super) fn contract_fingerprint(module: &sem::Module, definition: DefinitionId) -> String {
    if let Some(contract) = module.contract(definition) {
        return format!("{contract:?}");
    }
    if let Some(constant) = module
        .constants
        .iter()
        .find(|constant| constant.definition == definition)
    {
        return format!(
            "constant:{:?}",
            typing::synthesize(module, &constant.locals, &constant.value)
        );
    }
    for class in &module.classes {
        if let Some(slot) = class
            .direct_slots
            .iter()
            .find(|slot| slot.definition == definition || slot.accessor.definition == definition)
        {
            return format!(
                "slot:{}:{}{}:{}",
                class.definition.raw(),
                sem_kind_fingerprint(module, slot.kind),
                range_fingerprint(slot.range),
                sem_slot_mutability_label(slot.mutability)
            );
        }
    }
    "missing-contract".into()
}

/// Fingerprint of a generic's method table, the value of
/// [`QueryArtifact::MethodTable`]: whether the generic is sealed, then each
/// method and its specializers.
pub(super) fn method_table_fingerprint(module: &sem::Module, generic: DefinitionId) -> String {
    let Some(generic) = module
        .generics
        .iter()
        .find(|item| item.definition == generic)
    else {
        return "missing-method-table".into();
    };
    let methods = module
        .methods
        .iter()
        .filter(|method| method.generic == generic.id)
        .map(|method| fingerprint_method_lookup(module, method.definition))
        .collect::<Vec<_>>()
        .join(";");
    format!("{}:{methods}", generic.sealing.as_str())
}

/// The classes in a class's cone with each one's sealing and
/// abstractness, sorted by definition.
pub(super) fn class_cone(module: &sem::Module, class: sem::ClassId) -> Vec<(DefinitionId, String)> {
    let mut cone = Vec::new();
    for candidate in &module.classes {
        let mut current = Some(candidate.id);
        for _ in 0..=module.classes.len() {
            let Some(id) = current else {
                break;
            };
            if id == class {
                cone.push((candidate.definition, sem_class_sealing_label(candidate)));
                break;
            }
            current = module
                .classes
                .get(id.0 as usize)
                .and_then(|class| class.superclass);
        }
    }
    cone.sort_unstable();
    cone
}

/// Fingerprint of a class's cone, the value of [`QueryArtifact::ClassCone`]:
/// whether the class is closed and which classes the cone holds, each with
/// its sealing and abstractness, which is what a sealed class's
/// closed-world assumption reads.
pub(super) fn class_cone_fingerprint(module: &sem::Module, class: DefinitionId) -> String {
    let Some(class) = module.classes.iter().find(|item| item.definition == class) else {
        return "missing-class".into();
    };
    format!(
        "closed={}:cone={:?}",
        interloko_model::types::ClassHierarchy::is_closed(module, class.id),
        class_cone(module, class.id)
    )
}

pub(super) fn slot_init_fingerprint(module: &sem::Module, slot: &sem::Slot) -> String {
    default_fingerprint(module, slot.init_value.as_ref(), slot.initializer.as_ref())
}

/// An inherited slot's default is its declaring slot's, code included.
pub(super) fn effective_slot_init_fingerprint(
    module: &sem::Module,
    slot: &sem::EffectiveSlot,
) -> String {
    let initializer = module
        .classes
        .get(slot.source_class.0 as usize)
        .and_then(|class| class.direct_slots.get(slot.source_slot.0 as usize))
        .and_then(|declared| declared.initializer.as_ref());
    default_fingerprint(module, slot.init_value.as_ref(), initializer)
}

/// Fingerprints a slot default: what `make` evaluates, and the code of its
/// own it runs, when it has some.
pub(super) fn default_fingerprint(
    module: &sem::Module,
    init_value: Option<&sem::Expr>,
    initializer: Option<&sem::SlotInitializer>,
) -> String {
    let Some(init_value) = init_value else {
        return "none".into();
    };
    let mut out = String::new();
    fingerprint_sem_expr(module, init_value, &mut out);
    if let Some(initializer) = initializer {
        let _ = write!(out, "|code({} locals)=", initializer.locals.len());
        fingerprint_sem_expr(module, &initializer.value, &mut out);
    }
    out
}

pub(super) fn fingerprint_sem_block(module: &sem::Module, block: &sem::Block) -> String {
    let mut out = String::new();
    for statement in &block.statements {
        match statement {
            sem::Statement::Let(binding) => {
                out.push_str("let:");
                for local in &binding.locals {
                    let _ = write!(out, "{};", local.0);
                }
                out.push('=');
                fingerprint_sem_expr(module, &binding.value, &mut out);
            }
            sem::Statement::Expr(expr) => {
                out.push_str("effect=");
                fingerprint_sem_expr(module, expr, &mut out);
            }
        }
        out.push(';');
    }
    out.push_str("result=");
    fingerprint_sem_expr(module, &block.result, &mut out);
    out
}

/// A union type's members as a fingerprint: classes by definition, so the
/// fingerprint survives edits that renumber classes, in sorted order.
pub(super) fn union_fingerprint(module: &sem::Module, union: sem::UnionId) -> String {
    fn member(module: &sem::Module, ty: &sem::TypeObject) -> String {
        match ty {
            sem::TypeObject::Class(class) => format!(
                "class:{}",
                module
                    .classes
                    .get(class.0 as usize)
                    .map_or(0, |class| class.definition.raw())
            ),
            sem::TypeObject::Union(members) => {
                let mut members = members
                    .iter()
                    .map(|ty| member(module, ty))
                    .collect::<Vec<_>>();
                members.sort();
                members.join(",")
            }
            ty => format!("{ty:?}"),
        }
    }
    module
        .union_type_object(union)
        .map_or_else(String::new, |ty| member(module, ty))
}

pub(super) fn fingerprint_sem_expr(module: &sem::Module, expr: &sem::Expr, out: &mut String) {
    match expr {
        sem::Expr::ConstI64 { value, .. } => {
            let _ = write!(out, "i64({value})");
        }
        sem::Expr::ConstF64 { value, .. } => {
            let _ = write!(out, "f64({:#x})", value.to_bits());
        }
        sem::Expr::Const32 { value, .. } => {
            let _ = match value {
                sem::Number32::I32(value) => write!(out, "i32({value})"),
                sem::Number32::U32(value) => write!(out, "u32({value})"),
                sem::Number32::F32(bits) => write!(out, "f32({:#x})", bits.to_bits()),
            };
        }
        sem::Expr::ConstBool { value, .. } => {
            let _ = write!(out, "bool({value})");
        }
        sem::Expr::ConstChar { value, .. } => {
            let _ = write!(out, "char({:x})", u32::from(*value));
        }
        sem::Expr::StringLiteral { value, class, .. } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "string({definition}:{value:?})");
        }
        sem::Expr::SymbolLiteral { name, class, .. } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "symbol({definition}:#{name})");
        }
        sem::Expr::VectorLiteral {
            elements, class, ..
        } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "vector({definition}:");
            fingerprint_args(module, elements, out);
            out.push(')');
        }
        sem::Expr::Values {
            values,
            result_kinds,
            ..
        } => {
            out.push_str("values(");
            for kind in result_kinds {
                let _ = write!(out, "{};", sem_kind_fingerprint(module, *kind));
            }
            out.push(':');
            fingerprint_args(module, values, out);
            out.push(')');
        }
        sem::Expr::Local {
            local, result_kind, ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(out, "local({}:{result})", local.0);
        }
        sem::Expr::Capture {
            capture,
            result_kind,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(out, "capture({}:{result})", capture.0);
        }
        sem::Expr::ConstantRef {
            constant,
            result_kind,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let definition = module
                .constants
                .get(constant.0 as usize)
                .map_or(0, |constant| constant.definition.raw());
            let _ = write!(out, "constant({definition}:{result})");
        }
        sem::Expr::SlotDefault {
            class,
            slot,
            result_kind,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let definition = module
                .classes
                .get(class.0 as usize)
                .and_then(|class| class.direct_slots.get(slot.0 as usize))
                .map_or(0, |slot| slot.definition.raw());
            let _ = write!(out, "slot-default({definition}:{result})");
        }
        sem::Expr::ClassObject { class, .. } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "class-object({definition})");
        }
        sem::Expr::TypeObject { object, .. } => {
            let _ = write!(out, "type-object({})", object.display(module));
        }
        sem::Expr::KnownCallable { callable, .. } => {
            let fingerprint = sem_callable_fingerprint(module, *callable);
            let _ = write!(out, "known-callable({fingerprint})");
        }
        sem::Expr::Closure {
            closure,
            captures,
            result_kind,
            callable_signature,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            // The signature carries what an anonymous method took from the
            // one expected of it, which a callee's edit may change.
            let signature = sem_signature_fingerprint(module, callable_signature);
            let _ = write!(out, "closure({}:{result}:{signature}:", closure.0);
            for capture in captures {
                let kind = sem_kind_fingerprint(module, capture.kind);
                // A shared capture holds its local's cell, not a copy.
                let shared = if capture.shared { ":shared" } else { "" };
                let _ = write!(out, "{}:{}:{kind}{shared},", capture.id.0, capture.source.0);
            }
            // The body belongs to the enclosing definition: typing checks it
            // in place, and lowering emits it with the definition.
            if let Some(closure) = module.closures.get(closure.0 as usize) {
                let _ = write!(
                    out,
                    ":params={}:",
                    sem_kind_list_fingerprint(module, &closure.param_kinds)
                );
                if let Some(expected) = &closure.expected {
                    let _ = write!(
                        out,
                        "expected={:?}{}:",
                        expected.params,
                        if expected.results { "+results" } else { "" }
                    );
                }
                out.push_str(&fingerprint_sem_block(module, &closure.body));
            }
            out.push(')');
        }
        sem::Expr::GenericFunctionObject { generic, .. } => {
            let definition = module
                .generics
                .get(generic.0 as usize)
                .map_or(0, |generic| generic.definition.raw());
            let _ = write!(out, "generic-function-object({definition})");
        }
        sem::Expr::IntrinsicCall {
            intrinsic,
            args,
            result_kind,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(
                out,
                "intrinsic({}:{result}:",
                sem_intrinsic_label(*intrinsic)
            );
            fingerprint_args(module, args, out);
            out.push(')');
        }
        sem::Expr::HostCall {
            function,
            args,
            result_kind,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let name = module
                .host_functions
                .get(function.0 as usize)
                .map_or("?", |function| function.name.as_str());
            let _ = write!(out, "host-call({name}:{result}:");
            fingerprint_args(module, args, out);
            out.push(')');
        }
        sem::Expr::DirectCall { function, args, .. } => {
            let definition = module
                .functions
                .get(function.0 as usize)
                .map_or(0, |function| function.definition.raw());
            let _ = write!(out, "call({definition}:");
            fingerprint_args(module, args, out);
            out.push(')');
        }
        sem::Expr::CallableCall {
            callable,
            args,
            arguments,
            result_kinds,
            ..
        } => {
            let result = sem_kind_list_fingerprint(module, result_kinds);
            let arguments = call_arguments_label(*arguments);
            let _ = write!(out, "callable({result}{arguments}:");
            fingerprint_sem_expr(module, callable, out);
            out.push(':');
            fingerprint_args(module, args, out);
            out.push(')');
        }
        sem::Expr::GenericCall { generic, args, .. } => {
            let definition = module
                .generics
                .get(generic.0 as usize)
                .map_or(0, |generic| generic.definition.raw());
            let _ = write!(out, "generic({definition}:");
            fingerprint_args(module, args, out);
            out.push(')');
        }
        sem::Expr::Signal {
            condition,
            condition_class,
            result_kinds,
            ..
        } => {
            let definition = module
                .classes
                .get(condition_class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "signal({definition}:{result_kinds:?}:");
            fingerprint_sem_expr(module, condition, out);
            out.push(')');
        }
        sem::Expr::ClassOf { object, class, .. } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "class-of({definition}:");
            fingerprint_sem_expr(module, object, out);
            out.push(')');
        }
        sem::Expr::InstanceOf { value, class, .. } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "instance?({definition}:");
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::InstanceOfLimited { value, range, .. } => {
            let _ = write!(out, "instance?({}:", range_test_name(*range));
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::Cast { value, class, .. } => {
            let definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "as({definition}:");
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::CheckUnion { value, union, .. } => {
            let _ = write!(out, "check-union({}:", union_fingerprint(module, *union));
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::MakeObject {
            class,
            class_id,
            init_args,
            fields,
            ..
        } => {
            let definition = module
                .classes
                .get(class_id.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let _ = write!(out, "make({definition}:");
            fingerprint_sem_expr(module, class, out);
            out.push(':');
            for arg in init_args {
                let _ = write!(out, "arg{}:slot{}=", arg.keyword, arg.slot.0);
                fingerprint_sem_expr(module, &arg.value, out);
                out.push(',');
            }
            out.push(':');
            for field in fields {
                let kind = module
                    .classes
                    .get(class_id.0 as usize)
                    .and_then(|class| class.effective_slots.get(field.slot.0 as usize))
                    .map_or(String::from("error"), |slot| {
                        sem_kind_fingerprint(module, slot.kind)
                    });
                let _ = write!(
                    out,
                    "slot{}:{}:{kind}=",
                    field.slot.0,
                    sem_field_init_source_label(field.source)
                );
                fingerprint_sem_expr(module, &field.value, out);
                out.push(',');
            }
            out.push(')');
        }
        // The candidates follow the class hierarchy, so adding a subclass of
        // the bound changes this fingerprint too.
        sem::Expr::MakeRuntimeClass {
            class,
            bound,
            init_args,
            candidates,
            ..
        } => {
            let class_definition = |class: sem::ClassId| {
                module
                    .classes
                    .get(class.0 as usize)
                    .map_or(0, |class| class.definition.raw())
            };
            let _ = write!(out, "make-runtime-class({}:", class_definition(*bound));
            fingerprint_sem_expr(module, class, out);
            out.push(':');
            for arg in init_args {
                let _ = write!(out, "arg{}:slot{}=", arg.keyword, arg.slot.0);
                fingerprint_sem_expr(module, &arg.value, out);
                out.push(',');
            }
            for candidate in candidates {
                let _ = write!(
                    out,
                    ":candidate{}:{}",
                    class_definition(candidate.class),
                    candidate.missing_keyword.as_deref().unwrap_or("")
                );
                for field in &candidate.defaults {
                    let kind = module
                        .classes
                        .get(candidate.class.0 as usize)
                        .and_then(|class| class.effective_slots.get(field.slot.0 as usize))
                        .map_or(String::from("error"), |slot| {
                            sem_kind_fingerprint(module, slot.kind)
                        });
                    let _ = write!(out, ",slot{}:{kind}=", field.slot.0);
                    fingerprint_sem_expr(module, &field.value, out);
                }
            }
            out.push(')');
        }
        sem::Expr::AccessorCall {
            accessor,
            receiver,
            class,
            slot,
            result_kind,
            ..
        } => {
            let class_definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let slot_definition = module
                .classes
                .get(class.0 as usize)
                .and_then(|class| class.effective_slots.get(slot.0 as usize))
                .map_or(0, |slot| slot.definition.raw());
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(
                out,
                "accessor({}:{}.{}:{result}:",
                accessor.raw(),
                class_definition,
                slot_definition
            );
            fingerprint_sem_expr(module, receiver, out);
            out.push(')');
        }
        sem::Expr::SlotWrite {
            setter,
            receiver,
            value,
            class,
            slot,
            result_kind,
            ..
        } => {
            let class_definition = module
                .classes
                .get(class.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let slot_definition = module
                .classes
                .get(class.0 as usize)
                .and_then(|class| class.effective_slots.get(slot.0 as usize))
                .map_or(0, |slot| slot.definition.raw());
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(
                out,
                "slot-write({}:{}.{}:{result}:",
                setter.raw(),
                class_definition,
                slot_definition
            );
            fingerprint_sem_expr(module, receiver, out);
            out.push(',');
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::Negate { kind, value, .. } => {
            let _ = write!(out, "negate({}:", numeric_kind_label(*kind));
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::Convert { to, value, .. } => {
            let _ = write!(out, "convert({}:", numeric_kind_label(*to));
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::CheckRange { value, range, .. } => {
            let _ = write!(out, "check({}:", sem::limited_type_name(*range));
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::FloatCall { builtin, args, .. } => {
            let _ = write!(out, "float-call({}:", builtin.name());
            for arg in args {
                fingerprint_sem_expr(module, arg, out);
                out.push(',');
            }
            out.push(')');
        }
        sem::Expr::Binary {
            op, kind, lhs, rhs, ..
        } => {
            let _ = write!(out, "binary({op:?}:{}:", numeric_kind_label(*kind));
            fingerprint_sem_expr(module, lhs, out);
            out.push(',');
            fingerprint_sem_expr(module, rhs, out);
            out.push(')');
        }
        sem::Expr::Compare {
            op, kind, lhs, rhs, ..
        } => {
            let _ = write!(out, "compare({op:?}:{}:", numeric_kind_label(*kind));
            fingerprint_sem_expr(module, lhs, out);
            out.push(',');
            fingerprint_sem_expr(module, rhs, out);
            out.push(')');
        }
        sem::Expr::MixedCompare {
            op,
            lhs_kind,
            lhs,
            rhs,
            ..
        } => {
            let _ = write!(
                out,
                "exact-compare({op:?}:{}:",
                numeric_kind_label(*lhs_kind)
            );
            fingerprint_sem_expr(module, lhs, out);
            out.push(',');
            fingerprint_sem_expr(module, rhs, out);
            out.push(')');
        }
        sem::Expr::ValueEqual { lhs, rhs, kind, .. } => {
            let kind = sem_kind_fingerprint(module, *kind);
            let _ = write!(out, "value-eq({kind}:");
            fingerprint_sem_expr(module, lhs, out);
            out.push(',');
            fingerprint_sem_expr(module, rhs, out);
            out.push(')');
        }
        sem::Expr::Identical { lhs, rhs, .. } => {
            out.push_str("identical(");
            fingerprint_sem_expr(module, lhs, out);
            out.push(',');
            fingerprint_sem_expr(module, rhs, out);
            out.push(')');
        }
        sem::Expr::If {
            condition,
            refinement,
            then_branch,
            else_branch,
            ..
        } => {
            out.push_str("if(");
            fingerprint_sem_expr(module, condition, out);
            if let Some(refinement) = refinement {
                let kind = sem_kind_fingerprint(module, refinement.kind);
                let _ = write!(out, "|refine{}={kind}", refinement.local.0);
            }
            out.push('?');
            fingerprint_sem_expr(module, then_branch, out);
            out.push(':');
            fingerprint_sem_expr(module, else_branch, out);
            out.push(')');
        }
        sem::Expr::Discard { value, .. } => {
            out.push_str("discard(");
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::Handle { body, restart, .. } => {
            let definition = module
                .classes
                .get(restart.specializer.0 as usize)
                .map_or(0, |class| class.definition.raw());
            let condition = restart.condition_local.map_or(u32::MAX, |local| local.0);
            let _ = write!(
                out,
                "handle({definition}:{:?}:condition={condition}:body=",
                restart.result_kinds
            );
            fingerprint_sem_expr(module, body, out);
            if let Some(guard) = &restart.guard {
                out.push_str(":guard=");
                fingerprint_sem_expr(module, guard, out);
            }
            out.push_str(":restart=");
            fingerprint_sem_expr(module, &restart.body, out);
            out.push(')');
        }
        sem::Expr::AssignLocal {
            local,
            result_kind,
            value,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(out, "assign({}:{result}=", local.0);
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::AssignCapture {
            capture,
            result_kind,
            value,
            ..
        } => {
            let result = sem_kind_fingerprint(module, *result_kind);
            let _ = write!(out, "assign-capture({}:{result}=", capture.0);
            fingerprint_sem_expr(module, value, out);
            out.push(')');
        }
        sem::Expr::Loop {
            kind, test, body, ..
        } => {
            let _ = write!(out, "loop({}:test=", sem_loop_label(*kind));
            fingerprint_sem_expr(module, test, out);
            out.push_str(":body=");
            out.push_str(&fingerprint_sem_block(module, body));
            out.push(')');
        }
        sem::Expr::Block {
            exit,
            body,
            cleanup,
            ..
        } => {
            out.push_str("block(");
            if let Some(exit) = exit {
                let _ = write!(out, "exit={}:{:?}:", exit.local.0, exit.result_kinds);
            }
            out.push_str("body=");
            out.push_str(&fingerprint_sem_block(module, body));
            if let Some(cleanup) = cleanup {
                out.push_str(":cleanup=");
                out.push_str(&fingerprint_sem_block(module, cleanup));
            }
            out.push(')');
        }
        sem::Expr::Error { .. } => {
            out.push_str("error");
        }
    }
}

pub(super) fn fingerprint_args(module: &sem::Module, args: &[sem::Expr], out: &mut String) {
    for arg in args {
        fingerprint_sem_expr(module, arg, out);
        out.push(',');
    }
}
