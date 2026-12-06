//! Runtime execution, host-function adapters, turn limits, and call outcomes.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;

use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
use execution_tape::value::Value;
use execution_tape::vm::{Limits, Trap, TrapInfo, TurnOptions, Vm};

use crate::diagnostic::{Diagnostic, DiagnosticCode};
use crate::execution_trace::TraceCapture;
use crate::{lower, sem, tape};
use interloko_runtime::chooser::{ConditionChooser, ReportUnhandled};
use interloko_runtime::code::CodeUnit;
use interloko_runtime::control::ControlFault;
use interloko_runtime::driver::{self, Installed, RunFailure, RuntimeHost};
use interloko_runtime::{self as runtime, InterlokoHost};

use super::*;

/// Runtime mode for a session compile.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RuntimeMode {
    /// Compile only.
    CompileOnly,
    /// Compile and run zero-argument `main` when possible: compilation
    /// reported no errors ([`SessionArtifacts::check_runnable`]).
    RunMain,
    /// Compile and run zero-argument `main` while recording an execution
    /// trace, when compilation reported no errors.
    RunMainTraced {
        /// Evidence retained by the recording.
        detail: ExecutionTraceDetail,
    },
}

/// Result of running `main` through the session API.
///
/// A successful run carries the same owned [`FunctionValue`] that
/// [`SessionArtifacts::call_function`] returns: `main` is executed through the
/// typed scalar call path, so every tool renders and compares results through
/// one value model.
#[derive(Clone, Debug)]
pub enum RuntimeResult {
    /// `main` returned one scalar value.
    Returned(FunctionValue),
    /// No `main` function was available.
    MissingMain,
    /// `main` has parameters.
    MainHasParameters,
    /// Runtime trapped.
    Trap {
        /// Trap details.
        trap: TrapInfo,
    },
    /// A declared host function could not be executed. Session-driven runs
    /// supply no host-function handler, so any declared host call fails here.
    HostFunctionFailed {
        /// Loko-visible host function name.
        name: String,
        /// Precise handler or value-conversion failure.
        failure: HostFunctionFailure,
    },
    /// `main` does not return exactly one scalar value that can leave the
    /// runtime: a number, boolean, character or string, declared or held
    /// by an `<object>` result.
    UnsupportedResult {
        /// Declared result categories.
        declared: String,
    },
    /// A signalled condition found no applicable live handler. Handler search
    /// runs before any frame unwinds, so no cleanup ran on its behalf.
    UnhandledCondition {
        /// Source name of the condition's class.
        class: String,
        /// What the condition reports when a failed runtime check signalled
        /// it. Its code is the outcome's code.
        type_error: Option<alloc::boxed::Box<TypeErrorReport>>,
        /// What the condition reports when a send that found no applicable
        /// method signalled it. Its code is the outcome's code.
        no_applicable_method: Option<alloc::boxed::Box<NoApplicableMethodReport>>,
        /// What the condition reports when it is a `<constant-cycle-error>`.
        /// Its code is the outcome's code.
        constant_cycle: Option<alloc::boxed::Box<ConstantCycleReport>>,
    },
    /// A block exit procedure was called after its block had returned.
    ExpiredExit,
    /// A condition chooser aborted the run after every crossed cleanup ran.
    Aborted,
    /// The runtime ended the run for a reason the session does not classify.
    Failed {
        /// What the runtime reported.
        detail: String,
    },
}

impl RuntimeResult {
    /// Stable code for non-successful runtime/session outcomes. An
    /// unhandled `<type-error>` or `<no-applicable-method>` the runtime
    /// signalled ends the run with its own code, such as `type-error.cast`
    /// or `dispatch.no-applicable-method`.
    #[must_use]
    pub fn code(&self) -> Option<DiagnosticCode> {
        match self {
            Self::Returned(_) => None,
            Self::MissingMain => Some(DiagnosticCode::RuntimeMissingMain),
            Self::MainHasParameters => Some(DiagnosticCode::RuntimeMainHasParameters),
            Self::Trap { trap } => Some(trap_code(trap)),
            Self::HostFunctionFailed { .. } => Some(DiagnosticCode::RuntimeHostFunctionFailed),
            Self::UnsupportedResult { .. } => Some(DiagnosticCode::RuntimeUnsupportedResult),
            Self::UnhandledCondition {
                type_error,
                no_applicable_method,
                constant_cycle,
                ..
            } => Some(
                match (
                    type_error.as_ref().and_then(|report| report.kind()),
                    no_applicable_method,
                    constant_cycle,
                ) {
                    (Some(kind), _, _) => DiagnosticCode::from(kind),
                    (None, Some(report), _)
                        if report.code == DiagnosticCode::DispatchNoApplicableMethod.as_str() =>
                    {
                        DiagnosticCode::DispatchNoApplicableMethod
                    }
                    (None, _, Some(report))
                        if report.code
                            == DiagnosticCode::ConstantReadDuringInitialization.as_str() =>
                    {
                        DiagnosticCode::ConstantReadDuringInitialization
                    }
                    _ => DiagnosticCode::RuntimeUnhandledCondition,
                },
            ),
            Self::ExpiredExit => Some(DiagnosticCode::RuntimeExpiredExit),
            Self::Aborted => Some(DiagnosticCode::RuntimeAborted),
            Self::Failed { .. } => Some(DiagnosticCode::RuntimeFailed),
        }
    }

    /// Returns the scalar value returned by `main`, when the run succeeded.
    #[must_use]
    pub const fn value(&self) -> Option<&FunctionValue> {
        match self {
            Self::Returned(value) => Some(value),
            _ => None,
        }
    }
}

impl fmt::Display for RuntimeResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Returned(value) => write!(formatter, "returned {value}"),
            Self::MissingMain => formatter.write_str("missing main"),
            Self::MainHasParameters => formatter.write_str("main has parameters"),
            Self::Trap { trap } => fmt_trap(formatter, trap),
            Self::HostFunctionFailed { name, failure } => {
                write!(formatter, "host function `{name}` failed: {failure}")
            }
            Self::UnsupportedResult { declared } => {
                write!(
                    formatter,
                    "main result {declared} is not one supported scalar"
                )
            }
            Self::UnhandledCondition {
                class,
                type_error,
                no_applicable_method,
                constant_cycle,
            } => {
                write!(formatter, "unhandled condition {class}")?;
                write_condition_report(formatter, type_error, no_applicable_method, constant_cycle)
            }
            Self::ExpiredExit => formatter.write_str("block exit called after its block returned"),
            Self::Aborted => formatter.write_str("aborted by the condition chooser"),
            Self::Failed { detail } => write!(formatter, "runtime failed: {detail}"),
        }
    }
}

/// Writes `: <report>` after an unhandled condition's class when the
/// runtime signalled it for a failed check or send, or it reports a
/// constant read during its own initialization.
pub(super) fn write_condition_report(
    formatter: &mut fmt::Formatter<'_>,
    type_error: &Option<alloc::boxed::Box<TypeErrorReport>>,
    no_applicable_method: &Option<alloc::boxed::Box<NoApplicableMethodReport>>,
    constant_cycle: &Option<alloc::boxed::Box<ConstantCycleReport>>,
) -> fmt::Result {
    match (type_error, no_applicable_method, constant_cycle) {
        (Some(report), _, _) => write!(formatter, ": {report}"),
        (None, Some(report), _) => write!(formatter, ": {report}"),
        (None, None, Some(report)) => write!(formatter, ": {report}"),
        (None, None, None) => Ok(()),
    }
}

/// Returns the Loko condition an explicit tape trap signals, if any.
///
/// Traps raised by the VM itself (resource limits, failed host calls, ...)
/// are not Loko conditions and yield `None`.
#[must_use]
pub const fn loko_trap(trap: &TrapInfo) -> Option<lower::LokoTrap> {
    match trap.trap {
        Trap::TrapCode(code) => lower::LokoTrap::from_code(code),
        _ => None,
    }
}

pub(super) fn fmt_trap(formatter: &mut fmt::Formatter<'_>, trap: &TrapInfo) -> fmt::Result {
    match loko_trap(trap) {
        Some(condition) => write!(
            formatter,
            "runtime trap: {} ({trap})",
            condition.description()
        ),
        None => write!(formatter, "runtime trap: {trap}"),
    }
}

/// Owned scalar value passed to or returned by an Interloko direct function.
///
/// `FunctionValue` is `PartialEq` but deliberately not `Eq`: a
/// [`FunctionValue::Float`] compares with IEEE 754 equality, so a NaN result
/// is not equal to itself and `0.0 == -0.0`. Callers that need identity of the
/// returned bits compare [`f64::to_bits`] or the rendered literal text.
#[derive(Clone, Debug, PartialEq)]
pub enum FunctionValue {
    /// Signed integer value.
    Integer(i64),
    /// IEEE 754 binary64 float value.
    Float(f64),
    /// `<i32>` integer value.
    I32(i32),
    /// `<u32>` integer value.
    U32(u32),
    /// IEEE 754 binary32 float value, `<single-float>`.
    SingleFloat(f32),
    /// Boolean value.
    Boolean(bool),
    /// `<character>` value: a Unicode scalar value.
    Character(char),
    /// Runtime string value copied out of the execution host.
    String(String),
}

impl fmt::Display for FunctionValue {
    /// Renders the value as Loko literal text: integers in decimal, floats
    /// as their shortest round-trip literal (`1.0`, `2.5e-7`; `inf`, `-inf`,
    /// and `nan` for non-finite values), 32-bit values with their type
    /// suffix (`7i32`, `7u32`, `1.5f32`), booleans as `#t`/`#f`, and
    /// characters and strings quoted with Loko escapes, such as `'\n'`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(value) => write!(formatter, "{value}"),
            Self::Float(value) => write!(formatter, "{}", sem::FloatBits::from_f64(*value)),
            Self::I32(value) => write!(formatter, "{}", sem::Number32::I32(*value)),
            Self::U32(value) => write!(formatter, "{}", sem::Number32::U32(*value)),
            Self::SingleFloat(value) => write!(
                formatter,
                "{}",
                sem::Number32::F32(sem::SingleFloatBits::from_f32(*value))
            ),
            Self::Boolean(true) => formatter.write_str("#t"),
            Self::Boolean(false) => formatter.write_str("#f"),
            Self::Character(value) => {
                formatter.write_str(&interloko_runtime::character_literal(*value))
            }
            Self::String(value) => formatter.write_str(&interloko_runtime::string_literal(value)),
        }
    }
}

impl FunctionValue {
    /// Returns the scalar value's machine category.
    #[must_use]
    pub const fn kind(&self) -> FunctionValueKind {
        match self {
            Self::Integer(_) => FunctionValueKind::Integer,
            Self::Float(_) => FunctionValueKind::Float,
            Self::I32(_) => FunctionValueKind::I32,
            Self::U32(_) => FunctionValueKind::U32,
            Self::SingleFloat(_) => FunctionValueKind::SingleFloat,
            Self::Boolean(_) => FunctionValueKind::Boolean,
            Self::Character(_) => FunctionValueKind::Character,
            Self::String(_) => FunctionValueKind::String,
        }
    }
}

/// Scalar category accepted by the calm function-call API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FunctionValueKind {
    /// Signed integer value.
    Integer,
    /// IEEE 754 binary64 float value.
    Float,
    /// `<i32>` integer value.
    I32,
    /// `<u32>` integer value.
    U32,
    /// IEEE 754 binary32 float value.
    SingleFloat,
    /// Boolean value.
    Boolean,
    /// `<character>` value.
    Character,
    /// Runtime string value.
    String,
}

impl fmt::Display for FunctionValueKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer => formatter.write_str("integer"),
            Self::Float => formatter.write_str("float"),
            Self::I32 => formatter.write_str("i32"),
            Self::U32 => formatter.write_str("u32"),
            Self::SingleFloat => formatter.write_str("single-float"),
            Self::Boolean => formatter.write_str("boolean"),
            Self::Character => formatter.write_str("character"),
            Self::String => formatter.write_str("string"),
        }
    }
}

/// Successful scalar function call and its optional execution trace.
#[derive(Clone, Debug)]
pub struct FunctionCallOutcome {
    /// Scalar value returned by the function.
    pub value: FunctionValue,
    /// Recorded trace when tracing was requested.
    pub trace: Option<ExecutionTrace>,
    /// Heap accounting for the call, which is one runtime turn: what it
    /// allocated and what is still reachable from its result at the end.
    pub turn: TurnStats,
}

/// A runtime image that outlives calls.
///
/// [`SessionArtifacts::call_function`] runs each call on a fresh runtime
/// host. A `SessionRuntime` instead keeps one host, so long-lived runtime
/// state (interned symbols today, including those interned by calls that
/// trap) persists, and runs each call as one *turn*: the call allocates into
/// a nursery that is emptied when it returns or traps, so repeated calls do
/// not grow the heap.
///
/// It also keeps the VM that runs the calls, with the program installed
/// once, while calls keep passing the same artifacts. Calls with other
/// artifacts get a VM of their own. Guest code cannot tell the kept VM from
/// a fresh one: each call finds the call's program as its only unit and no
/// aggregates, and the VM holds no host between calls.
pub struct SessionRuntime {
    host: InterlokoHost,
    pub(super) vm: Option<ParkedVm>,
    limits: RunLimits,
}

impl SessionRuntime {
    /// A fresh runtime image for `tape`, with no VM yet, whose calls run
    /// under `limits`.
    fn new(tape: &tape::TapeModule, limits: RunLimits) -> Self {
        Self {
            host: InterlokoHost::new(tape.runtime().clone()),
            vm: None,
            limits,
        }
    }

    /// Returns the limits this runtime's calls run under.
    #[must_use]
    pub const fn run_limits(&self) -> RunLimits {
        self.limits
    }

    /// Sets the limits later calls run under.
    pub fn set_run_limits(&mut self, limits: RunLimits) {
        self.limits = limits;
        if let Some(parked) = self.vm.as_mut() {
            parked.vm.set_limits(limits.vm_limits());
        }
    }

    /// Runs `function_name` from `artifacts` as one turn of this runtime.
    ///
    /// `artifacts` must have the runtime layout the image was created with;
    /// otherwise the call fails with
    /// [`FunctionCallError::RuntimeLayoutChanged`] and the image is
    /// untouched. Artifacts whose compilation reported errors are refused
    /// with [`FunctionCallError::CompilationFailed`]
    /// ([`SessionArtifacts::check_runnable`]), even when the image was made
    /// for earlier artifacts that could run.
    pub fn call_function(
        &mut self,
        artifacts: &SessionArtifacts,
        function_name: &str,
        arguments: &[FunctionValue],
        trace: Option<ExecutionTraceDetail>,
    ) -> Result<FunctionCallOutcome, FunctionCallError> {
        self.call_function_with(
            artifacts,
            function_name,
            arguments,
            trace,
            CallServices::default(),
        )
    }

    /// Runs `function_name` as one turn of this runtime with embedding
    /// services; see [`SessionArtifacts::call_function_with`].
    ///
    /// A chooser that hot-swaps code installs units for this call only: the
    /// next call runs `artifacts` as compiled, on a new VM. The turn stays
    /// open while the chooser decides.
    pub fn call_function_with<'a>(
        &mut self,
        artifacts: &'a SessionArtifacts,
        function_name: &str,
        arguments: &[FunctionValue],
        trace: Option<ExecutionTraceDetail>,
        services: CallServices<'a>,
    ) -> Result<FunctionCallOutcome, FunctionCallError> {
        let tape = artifacts.runnable_tape()?;
        if *self.host.layout() != *tape.runtime() {
            return Err(FunctionCallError::RuntimeLayoutChanged);
        }
        call_function(
            &artifacts.sem,
            &artifacts.host_registry,
            tape,
            self,
            function_name,
            arguments,
            trace,
            services,
        )
    }

    /// Returns the sizes of the whole runtime heap. Between turns the
    /// nursery is empty, so this is the image.
    #[must_use]
    pub fn heap_stats(&self) -> HeapStats {
        self.host.heap_stats()
    }
}

/// Embedding callback for scalar functions declared through
/// [`sem::HostMetaRegistry`].
///
/// The compiler/runtime adapter owns conversion between VM values and
/// [`FunctionValue`]. Implementors receive only owned scalar values and cannot
/// access the Interloko heap or VM directly.
pub trait HostFunctionHandler {
    /// Executes one declared host function.
    fn call(
        &mut self,
        function: &sem::HostFunction,
        arguments: &[FunctionValue],
    ) -> Result<FunctionValue, HostFunctionFailure>;
}

/// A host-function handler's bounded, caller-facing rejection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostFunctionFailure {
    message: String,
}

impl HostFunctionFailure {
    /// Creates a failure with a human-readable explanation.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the handler-provided explanation.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for HostFunctionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Failure to prepare or execute a scalar Interloko direct function call.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum FunctionCallError {
    /// Compilation reported errors, so its code may not run or be
    /// installed. Every error-severity diagnostic blocks: semantic errors,
    /// error-severity typing findings such as a strict definition's
    /// `typing.unproved-*` errors, and internal lowering failures. Warnings
    /// never do.
    CompilationFailed {
        /// Each error as `(index, diagnostic)`, where `index` is its position
        /// in [`SessionArtifacts::diagnostics`] and so names its EOP object
        /// `diagnostic:d<index>`. The diagnostic carries the typing
        /// `decision` id and a strict error's `fix:` notes.
        errors: Vec<(usize, Diagnostic)>,
    },
    /// The artifacts do not contain an emitted tape program.
    TapeUnavailable,
    /// The requested function was not present in the semantic artifacts.
    MissingFunction {
        /// Requested function name.
        name: String,
    },
    /// Supplied argument count differs from the function signature.
    ArgumentCountMismatch {
        /// Requested function name.
        name: String,
        /// Declared parameter count.
        expected: usize,
        /// Supplied argument count.
        actual: usize,
    },
    /// One scalar argument cannot satisfy the declared parameter category.
    ArgumentTypeMismatch {
        /// Requested function name.
        name: String,
        /// Zero-based argument position.
        index: usize,
        /// Declared semantic category.
        expected: String,
        /// Supplied scalar category.
        actual: FunctionValueKind,
    },
    /// An integer argument is outside its parameter's
    /// `limited(<integer>, ...)` range, which the function's body assumes:
    /// a Loko caller checks the argument, and so does the host's entry.
    ArgumentOutOfRange {
        /// Requested function name.
        name: String,
        /// Zero-based argument position.
        index: usize,
        /// Declared parameter type, such as
        /// `limited(<integer>, min: 0, max: 255)`.
        expected: String,
        /// Supplied integer.
        value: i64,
    },
    /// A valid scalar argument could not be represented in the runtime host.
    ArgumentMaterializationFailed {
        /// Zero-based argument position.
        index: usize,
        /// Supplied scalar category.
        kind: FunctionValueKind,
    },
    /// Runtime trapped during verified execution.
    Trap {
        /// Trap details.
        trap: alloc::boxed::Box<TrapInfo>,
        /// Partial trace captured before the trap, when requested.
        trace: Option<ExecutionTrace>,
    },
    /// A declared host function could not be executed by the embedding
    /// handler.
    HostFunctionFailed {
        /// Loko-visible host function name.
        name: String,
        /// Precise handler or value-conversion failure.
        failure: HostFunctionFailure,
        /// Partial trace captured before the failed host call, when requested.
        trace: Option<ExecutionTrace>,
    },
    /// The function does not return exactly one supported scalar value: a
    /// number, boolean, character or string, declared or held by an
    /// `<object>` result.
    UnsupportedResult {
        /// Requested function name.
        name: String,
        /// Declared result categories.
        declared: String,
    },
    /// A declared string result could not be recovered from the runtime host.
    ResultMaterializationFailed {
        /// Requested function name.
        name: String,
    },
    /// The runtime could not open or close the call's turn.
    TurnFailed {
        /// Underlying runtime error.
        error: runtime::RuntimeError,
    },
    /// A [`SessionRuntime`] was asked to run artifacts whose runtime layout
    /// differs from the one its image was built for.
    RuntimeLayoutChanged,
    /// The program could not be installed and linked into the call's VM.
    Link {
        /// Why linking failed.
        error: driver::LinkError,
    },
    /// A signalled condition found no applicable live handler.
    UnhandledCondition {
        /// Source name of the condition's class.
        class: String,
        /// What the condition reports when a failed runtime check signalled
        /// it.
        type_error: Option<alloc::boxed::Box<TypeErrorReport>>,
        /// What the condition reports when a send that found no applicable
        /// method signalled it.
        no_applicable_method: Option<alloc::boxed::Box<NoApplicableMethodReport>>,
        /// What the condition reports when it is a `<constant-cycle-error>`.
        constant_cycle: Option<alloc::boxed::Box<ConstantCycleReport>>,
        /// Partial trace captured up to the signal, when requested.
        trace: Option<ExecutionTrace>,
    },
    /// A block exit procedure was called after its block had returned.
    ExpiredExit {
        /// Partial trace captured up to the call, when requested.
        trace: Option<ExecutionTrace>,
    },
    /// A condition chooser aborted the call after every crossed cleanup ran.
    Aborted {
        /// Trace of the whole run, including the unwinding, when requested.
        trace: Option<ExecutionTrace>,
    },
    /// The runtime ended the call for a reason the session does not classify.
    RuntimeFailed {
        /// What the runtime reported.
        detail: String,
        /// Partial trace captured before the failure, when requested.
        trace: Option<ExecutionTrace>,
    },
}

/// Embedding services for one direct-function call.
#[derive(Default)]
pub struct CallServices<'a> {
    /// Answers declared host functions.
    pub host_functions: Option<&'a mut dyn HostFunctionHandler>,
    /// Chooses a restart for conditions no live handler accepts. Without
    /// one, they are reported unhandled.
    pub chooser: Option<&'a mut dyn ConditionChooser>,
}

impl fmt::Display for FunctionCallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CompilationFailed { errors } => write_compilation_errors(formatter, errors),
            Self::TapeUnavailable => formatter.write_str("tape unavailable"),
            Self::MissingFunction { name } => write!(formatter, "missing function `{name}`"),
            Self::ArgumentCountMismatch {
                name,
                expected,
                actual,
            } => write!(
                formatter,
                "function `{name}` expects {expected} argument(s), received {actual}"
            ),
            Self::ArgumentTypeMismatch {
                name,
                index,
                expected,
                actual,
            } => write!(
                formatter,
                "function `{name}` argument {index} expects {expected}, received {actual}"
            ),
            Self::ArgumentOutOfRange {
                name,
                index,
                expected,
                value,
            } => write!(
                formatter,
                "function `{name}` argument {index} expects {expected}, received {value}"
            ),
            Self::ArgumentMaterializationFailed { index, kind } => write!(
                formatter,
                "function argument {index} of kind {kind} could not enter the runtime"
            ),
            Self::Trap { trap, .. } => fmt_trap(formatter, trap),
            Self::HostFunctionFailed { name, failure, .. } => {
                write!(formatter, "host function `{name}` failed: {failure}")
            }
            Self::UnsupportedResult { name, declared } => write!(
                formatter,
                "function `{name}` result {declared} is not one supported scalar"
            ),
            Self::ResultMaterializationFailed { name } => write!(
                formatter,
                "function `{name}` returned a runtime value that could not be inspected"
            ),
            Self::TurnFailed { error } => write!(formatter, "runtime turn failed: {error:?}"),
            Self::RuntimeLayoutChanged => {
                formatter.write_str("the runtime image was built for a different runtime layout")
            }
            Self::Link { error } => write!(formatter, "cannot link the program: {error}"),
            Self::UnhandledCondition {
                class,
                type_error,
                no_applicable_method,
                constant_cycle,
                ..
            } => {
                write!(formatter, "unhandled condition {class}")?;
                write_condition_report(formatter, type_error, no_applicable_method, constant_cycle)
            }
            Self::ExpiredExit { .. } => {
                formatter.write_str("block exit called after its block returned")
            }
            Self::Aborted { .. } => formatter.write_str("aborted by the condition chooser"),
            Self::RuntimeFailed { detail, .. } => write!(formatter, "runtime failed: {detail}"),
        }
    }
}

impl core::error::Error for FunctionCallError {}

/// Writes the errors that block running as one line: each error's
/// `diagnostic:d<n>` id, code, span, and typing decision when it has one.
pub(super) fn write_compilation_errors(
    formatter: &mut fmt::Formatter<'_>,
    errors: &[(usize, Diagnostic)],
) -> fmt::Result {
    let plural = if errors.len() == 1 { "" } else { "s" };
    write!(
        formatter,
        "compilation reported {} error{plural}: ",
        errors.len()
    )?;
    for (position, (index, diagnostic)) in errors.iter().enumerate() {
        if position > 0 {
            formatter.write_str("; ")?;
        }
        write!(
            formatter,
            "diagnostic:d{index} {} at {}..{}",
            diagnostic.code, diagnostic.span.start, diagnostic.span.end
        )?;
        if let Some(decision) = diagnostic.args.iter().find(|arg| arg.name == "decision") {
            write!(formatter, " ({})", decision.value.render())?;
        }
    }
    Ok(())
}

pub(super) fn run_main(
    module: &sem::Module,
    host_registry: &sem::HostMetaRegistry,
    tape: &tape::TapeModule,
    limits: RunLimits,
) -> RuntimeResult {
    run_main_with_trace(module, host_registry, tape, limits, None).0
}

pub(super) fn run_main_with_trace(
    module: &sem::Module,
    host_registry: &sem::HostMetaRegistry,
    tape: &tape::TapeModule,
    limits: RunLimits,
    trace: Option<ExecutionTraceDetail>,
) -> (RuntimeResult, Option<ExecutionTrace>) {
    match call_function(
        module,
        host_registry,
        tape,
        &mut SessionRuntime::new(tape, limits),
        "main",
        &[],
        trace,
        CallServices::default(),
    ) {
        Ok(outcome) => (RuntimeResult::Returned(outcome.value), outcome.trace),
        Err(error) => runtime_result_for_main_error(module, error),
    }
}

pub(super) fn runtime_result_for_main_error(
    module: &sem::Module,
    error: FunctionCallError,
) -> (RuntimeResult, Option<ExecutionTrace>) {
    match error {
        FunctionCallError::CompilationFailed { .. }
        | FunctionCallError::TapeUnavailable
        | FunctionCallError::MissingFunction { .. } => (RuntimeResult::MissingMain, None),
        FunctionCallError::ArgumentCountMismatch { .. }
        | FunctionCallError::ArgumentTypeMismatch { .. }
        | FunctionCallError::ArgumentOutOfRange { .. }
        | FunctionCallError::ArgumentMaterializationFailed { .. } => {
            (RuntimeResult::MainHasParameters, None)
        }
        FunctionCallError::Trap { trap, trace } => (RuntimeResult::Trap { trap: *trap }, trace),
        FunctionCallError::UnhandledCondition {
            class,
            type_error,
            no_applicable_method,
            constant_cycle,
            trace,
        } => (
            RuntimeResult::UnhandledCondition {
                class,
                type_error,
                no_applicable_method,
                constant_cycle,
            },
            trace,
        ),
        FunctionCallError::ExpiredExit { trace } => (RuntimeResult::ExpiredExit, trace),
        FunctionCallError::Aborted { trace } => (RuntimeResult::Aborted, trace),
        FunctionCallError::RuntimeFailed { detail, trace } => {
            (RuntimeResult::Failed { detail }, trace)
        }
        FunctionCallError::HostFunctionFailed {
            name,
            failure,
            trace,
        } => (RuntimeResult::HostFunctionFailed { name, failure }, trace),
        FunctionCallError::UnsupportedResult { declared, .. } => {
            (RuntimeResult::UnsupportedResult { declared }, None)
        }
        FunctionCallError::ResultMaterializationFailed { name } => {
            let declared = module
                .functions
                .iter()
                .find(|function| function.name == name)
                .map_or_else(
                    || "<unknown>".into(),
                    |function| sem_kind_list_label(module, &function.result_kinds),
                );
            (RuntimeResult::UnsupportedResult { declared }, None)
        }
        // `main` runs on a fresh host with the artifacts' own layout, so its
        // turn always opens and closes.
        FunctionCallError::TurnFailed { .. }
        | FunctionCallError::RuntimeLayoutChanged
        | FunctionCallError::Link { .. } => (
            RuntimeResult::UnsupportedResult {
                declared: error.to_string(),
            },
            None,
        ),
    }
}

/// Runs one call as one turn of `image`: allocations go to its nursery,
/// and the turn is finished when the call returns or aborted when it fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal call plumbing shared by the public call entry points"
)]
pub(super) fn call_function<'a>(
    module: &sem::Module,
    host_registry: &'a sem::HostMetaRegistry,
    tape: &tape::TapeModule,
    image: &mut SessionRuntime,
    function_name: &str,
    arguments: &[FunctionValue],
    trace: Option<ExecutionTraceDetail>,
    services: CallServices<'a>,
) -> Result<FunctionCallOutcome, FunctionCallError> {
    let SessionRuntime {
        host: runtime,
        vm,
        limits,
    } = image;
    runtime
        .begin_turn()
        .map_err(|error| FunctionCallError::TurnFailed { error })?;
    let body = run_turn_body(
        module,
        host_registry,
        tape,
        &mut *runtime,
        (vm, *limits),
        function_name,
        arguments,
        trace,
        CallServices {
            host_functions: services
                .host_functions
                .map(|handler| -> &mut dyn HostFunctionHandler { handler }),
            chooser: services
                .chooser
                .map(|chooser| -> &mut dyn ConditionChooser { chooser }),
        },
    );
    match body {
        Ok((value, trace, output)) => match runtime.finish_turn(&output, &mut []) {
            Ok(turn) => Ok(FunctionCallOutcome { value, trace, turn }),
            // A refused evacuation leaves the turn open; abort it so the
            // image is as the call found it (apart from the symbols it
            // interned, which stay) and the next call can begin.
            Err(error) => {
                runtime
                    .abort_turn()
                    .map_err(|error| FunctionCallError::TurnFailed { error })?;
                Err(FunctionCallError::TurnFailed { error })
            }
        },
        Err(error) => {
            runtime
                .abort_turn()
                .map_err(|error| FunctionCallError::TurnFailed { error })?;
            Err(error)
        }
    }
}

/// Returns the call's materialized result, its trace, and the raw VM
/// results, which stay valid until the turn ends.
#[expect(
    clippy::too_many_arguments,
    reason = "internal call plumbing shared by the public call entry points"
)]
pub(super) fn run_turn_body<'a>(
    module: &sem::Module,
    host_registry: &'a sem::HostMetaRegistry,
    tape: &tape::TapeModule,
    runtime: &'a mut InterlokoHost,
    (vm, limits): (&mut Option<ParkedVm>, RunLimits),
    function_name: &str,
    arguments: &[FunctionValue],
    trace: Option<ExecutionTraceDetail>,
    services: CallServices<'a>,
) -> Result<(FunctionValue, Option<ExecutionTrace>, Vec<Value>), FunctionCallError> {
    let CallServices {
        host_functions: handler,
        chooser,
    } = services;
    let mut report_unhandled = ReportUnhandled;
    let chooser: &mut dyn ConditionChooser = match chooser {
        Some(chooser) => chooser,
        None => &mut report_unhandled,
    };
    let function = module
        .functions
        .iter()
        .find(|function| function.name == function_name)
        .ok_or_else(|| FunctionCallError::MissingFunction {
            name: function_name.to_string(),
        })?;
    if function.param_kinds.len() != arguments.len() {
        return Err(FunctionCallError::ArgumentCountMismatch {
            name: function_name.to_string(),
            expected: function.param_kinds.len(),
            actual: arguments.len(),
        });
    }
    let entry = tape
        .functions
        .get(function.id.0 as usize)
        .copied()
        .ok_or_else(|| FunctionCallError::MissingFunction {
            name: function_name.to_string(),
        })?;

    let host = SharedFunctionCallHost::new(runtime, host_registry.functions(), handler);
    let mut runtime_arguments = Vec::with_capacity(arguments.len());
    for (index, (argument, expected)) in arguments
        .iter()
        .zip(function.param_kinds.iter().copied())
        .enumerate()
    {
        // The body assumes a limited parameter's range, so the host's
        // entry checks it as a Loko caller would.
        if let (FunctionValue::Integer(value), Some(range)) = (
            argument,
            function.param_ranges.get(index).copied().flatten(),
        ) && !range.contains(*value)
        {
            return Err(FunctionCallError::ArgumentOutOfRange {
                name: function_name.to_string(),
                index,
                expected: sem::limited_type_name(range),
                value: *value,
            });
        }
        let value = match (argument, expected) {
            (FunctionValue::Integer(value), sem::ValueKind::I64) => Value::I64(*value),
            (FunctionValue::Float(value), sem::ValueKind::F64) => Value::F64(*value),
            (FunctionValue::I32(value), sem::ValueKind::I32) => Value::I32(*value),
            (FunctionValue::U32(value), sem::ValueKind::U32) => Value::U32(*value),
            (FunctionValue::SingleFloat(value), sem::ValueKind::F32) => Value::F32(*value),
            (FunctionValue::Boolean(value), sem::ValueKind::Bool) => Value::Bool(*value),
            (FunctionValue::Character(value), sem::ValueKind::Char) => {
                Value::U32(u32::from(*value))
            }
            (FunctionValue::String(value), sem::ValueKind::String(_)) => host
                .make_string(value)
                .map_err(|_| FunctionCallError::ArgumentMaterializationFailed {
                    index,
                    kind: argument.kind(),
                })?,
            // An `<object>` parameter takes any of them, boxed, and a
            // union parameter any of its values: the body assumes the union,
            // so the host's entry checks it as a Loko caller would.
            (argument, sem::ValueKind::Any) => host.box_top(argument).map_err(|_| {
                FunctionCallError::ArgumentMaterializationFailed {
                    index,
                    kind: argument.kind(),
                }
            })?,
            (argument, sem::ValueKind::Union(union))
                if module
                    .union_type_object(union)
                    .is_some_and(|union| function_value_in(module, argument, union)) =>
            {
                host.box_top(argument).map_err(|_| {
                    FunctionCallError::ArgumentMaterializationFailed {
                        index,
                        kind: argument.kind(),
                    }
                })?
            }
            _ => {
                return Err(FunctionCallError::ArgumentTypeMismatch {
                    name: function_name.to_string(),
                    index,
                    expected: sem_kind_label(module, expected),
                    actual: argument.kind(),
                });
            }
        };
        runtime_arguments.push(value);
    }

    let mut parked = match vm.take() {
        Some(parked) if Arc::ptr_eq(parked.installed.code(), &tape.code) => parked,
        _ => {
            ParkedVm::new(&tape.code, limits).map_err(|error| FunctionCallError::Link { error })?
        }
    };
    let mut capture = trace.map(|detail| TraceCapture::new(tape.program(), detail));
    // The call's host borrows the image for this call only; the parked VM
    // runs on it and gets its idle host back before it is parked again.
    let (mut lent, idle) = parked.vm.replace_host(host.clone());
    let run = {
        let mut options = TurnOptions::default();
        if let Some(capture) = capture.as_mut() {
            options = options.trace(capture.mask(), capture.sink());
        }
        driver::run_installed(
            &mut lent,
            &mut parked.installed,
            entry,
            &runtime_arguments,
            options,
            chooser,
        )
    };
    *vm = ParkedVm::park(lent.replace_host(idle).0, parked.installed);
    let output = match run {
        Ok(outcome) => outcome.outputs,
        Err(failure) => {
            let trace = capture.map(TraceCapture::finish);
            if let Some((name, failure)) = host.failure() {
                return Err(FunctionCallError::HostFunctionFailed {
                    name,
                    failure,
                    trace,
                });
            }
            return Err(match failure {
                // The condition belongs to the call's turn, which is still
                // open, so a failed check's `<type-error>` or a failed
                // send's `<no-applicable-method>` can be read before it
                // aborts. One the program signalled itself is an ordinary
                // unhandled condition.
                RunFailure::Control {
                    fault:
                        ControlFault::UnhandledCondition {
                            class,
                            condition,
                            failed_check,
                        },
                    ..
                } => FunctionCallError::UnhandledCondition {
                    class: tape
                        .runtime()
                        .class(class)
                        .map_or_else(|| format!("class#{}", class.0), |class| class.name.clone()),
                    type_error: failed_check
                        .then(|| host.type_error_report(condition))
                        .flatten()
                        .map(alloc::boxed::Box::new),
                    no_applicable_method: failed_check
                        .then(|| host.no_applicable_method_report(condition))
                        .flatten()
                        .map(alloc::boxed::Box::new),
                    // Compiled code signals it, as a program signals its
                    // own conditions, so it is read whoever signalled it.
                    constant_cycle: host
                        .constant_cycle_report(condition)
                        .map(alloc::boxed::Box::new),
                    trace,
                },
                RunFailure::Control {
                    fault: ControlFault::ExpiredExit { .. },
                    ..
                } => FunctionCallError::ExpiredExit { trace },
                RunFailure::Aborted { .. } => FunctionCallError::Aborted { trace },
                RunFailure::Link(error) => FunctionCallError::Link { error },
                failure @ RunFailure::UnsupportedStatus { .. } => {
                    FunctionCallError::RuntimeFailed {
                        detail: failure.to_string(),
                        trace,
                    }
                }
                RunFailure::Control { trap, .. } | RunFailure::Trap(trap) => {
                    FunctionCallError::Trap { trap, trace }
                }
            });
        }
    };

    let value = match (function.result_kinds.as_slice(), output.as_slice()) {
        ([sem::ValueKind::I64], [Value::I64(value)]) => FunctionValue::Integer(*value),
        ([sem::ValueKind::F64], [Value::F64(value)]) => FunctionValue::Float(*value),
        ([sem::ValueKind::I32], [Value::I32(value)]) => FunctionValue::I32(*value),
        ([sem::ValueKind::U32], [Value::U32(value)]) => FunctionValue::U32(*value),
        ([sem::ValueKind::F32], [Value::F32(value)]) => FunctionValue::SingleFloat(*value),
        ([sem::ValueKind::Bool], [Value::Bool(value)]) => FunctionValue::Boolean(*value),
        // A character register holds only scalar values; anything else
        // fails to materialize rather than pass as one.
        ([sem::ValueKind::Char], [Value::U32(value)]) => {
            FunctionValue::Character(char::from_u32(*value).ok_or_else(|| {
                FunctionCallError::ResultMaterializationFailed {
                    name: function_name.to_string(),
                }
            })?)
        }
        ([sem::ValueKind::String(_)], [value]) => {
            FunctionValue::String(host.string_text(value).map_err(|_| {
                FunctionCallError::ResultMaterializationFailed {
                    name: function_name.to_string(),
                }
            })?)
        }
        // An `<object>` or union result holding a number, boolean,
        // character or string is reported as that value.
        ([sem::ValueKind::Any | sem::ValueKind::Union(_)], [value]) => host
            .top_value(value)
            .ok_or_else(|| FunctionCallError::UnsupportedResult {
                name: function_name.to_string(),
                declared: sem_kind_list_label(module, &function.result_kinds),
            })?,
        _ => {
            return Err(FunctionCallError::UnsupportedResult {
                name: function_name.to_string(),
                declared: sem_kind_list_label(module, &function.result_kinds),
            });
        }
    };

    Ok((value, capture.map(TraceCapture::finish), output))
}

/// A VM kept by a [`SessionRuntime`] between calls, with the code installed
/// in it.
///
/// Parking keeps only what a fresh VM for the same code would have: the
/// control tags and the one installed unit. It also keeps the VM's run
/// buffers, sized for the largest call so far, so later calls reuse them.
/// Calls lend it their own host.
pub(super) struct ParkedVm {
    pub(super) vm: Vm<Idle>,
    pub(super) installed: Installed,
}

/// What one call of a session's code may spend before it traps.
///
/// A [`SessionRuntime`] runs every call under its limits, and
/// [`SessionArtifacts`] run one-off calls, and a compile's `main`, under
/// theirs; a session gives the artifacts it compiles its own
/// ([`CompilerSession::set_run_limits`]). The defaults let ordinary
/// programs recurse tens of thousands of calls deep and run for a few
/// seconds, while a runaway loop or recursion still ends in a trap.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunLimits {
    /// Fuel the call may burn: each VM instruction costs one unit, and each
    /// runtime host call [`runtime::HOST_CALL_FUEL`] more, as a host call
    /// does about that much more work. Running out traps with
    /// `fuel limit exceeded`.
    pub fuel: u64,
    /// How deep the call's stack may grow, in VM frames: one per Loko call,
    /// plus the frames of closures, adapters and handlers between them.
    /// A call going deeper signals `<stack-overflow-error>`, whose
    /// handlers get [`runtime::driver::STACK_OVERFLOW_HEADROOM`] more
    /// frames; past those it traps with `call depth limit exceeded`.
    pub max_call_depth: usize,
}

impl RunLimits {
    /// Fuel a call gets by default: ten times what a session allowed when
    /// host calls had a separate budget, a second or two of arithmetic and
    /// several seconds of object-heavy code before a runaway call traps.
    pub const DEFAULT_FUEL: u64 = 1_000_000_000;

    /// Call depth a call gets by default.
    pub const DEFAULT_MAX_CALL_DEPTH: usize = 100_000;

    /// The default limits: [`Self::DEFAULT_FUEL`] and
    /// [`Self::DEFAULT_MAX_CALL_DEPTH`].
    pub const DEFAULT: Self = Self {
        fuel: Self::DEFAULT_FUEL,
        max_call_depth: Self::DEFAULT_MAX_CALL_DEPTH,
    };

    /// The VM limits a call under these limits runs with.
    ///
    /// Fuel is the one budget for a call's work. Host calls are charged as
    /// fuel ([`runtime::HOST_CALL_FUEL`]), so the VM's own count of them is
    /// unbounded, and its separate budgets for contract checks, aggregate
    /// construction and copied bytes, each of which grows with the work
    /// instructions do, get as many units as there is fuel. The VM's frame
    /// limit, which also counts the frames of computations it keeps saved,
    /// leaves the default room for those above the call depth.
    fn vm_limits(self) -> Limits {
        let defaults = Limits::default();
        Limits {
            fuel: self.fuel,
            max_call_depth: self.max_call_depth,
            max_frames: self.max_call_depth.saturating_add(defaults.max_frames),
            max_host_calls: u64::MAX,
            max_contract_work: self.fuel.max(defaults.max_contract_work),
            max_aggregate_work: self.fuel.max(defaults.max_aggregate_work),
            max_payload_work: self.fuel.max(defaults.max_payload_work),
            ..defaults
        }
    }
}

impl Default for RunLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl ParkedVm {
    fn new(code: &Arc<CodeUnit>, limits: RunLimits) -> Result<Self, driver::LinkError> {
        let mut vm = Vm::new(Idle, limits.vm_limits());
        let installed = driver::install(&mut vm, code)?;
        Ok(Self { vm, installed })
    }

    /// Keeps `vm` for the next call of the same code, unless the call left
    /// more than a fresh VM would hold.
    fn park(mut vm: Vm<Idle>, installed: Installed) -> Option<Self> {
        // A chooser hot-swapped code: VM units are never removed, so keeping
        // the VM would keep every swapped-in unit for the image's lifetime.
        if vm.units().len() != 1 {
            return None;
        }
        // Aggregates reachable from a result outlive the run; the call has
        // read its result, and the next call must not see them.
        vm.aggregates_mut().clear();
        Some(Self { vm, installed })
    }
}

/// The host a parked VM holds; no guest code runs against it.
pub(super) struct Idle;

impl Host for Idle {
    fn call(
        &mut self,
        _symbol: &str,
        _sig_hash: SigHash,
        _args: &[ValueRef<'_>],
        _rets: &mut [Value],
        _context: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        Err(HostError::UnknownSymbol)
    }
}

#[derive(Clone)]
pub(super) struct SharedFunctionCallHost<'a>(Rc<RefCell<FunctionCallHost<'a>>>);

impl<'a> SharedFunctionCallHost<'a> {
    fn new(
        runtime: &'a mut InterlokoHost,
        functions: &'a [sem::HostFunction],
        handler: Option<&'a mut dyn HostFunctionHandler>,
    ) -> Self {
        Self(Rc::new(RefCell::new(FunctionCallHost {
            runtime,
            functions,
            handler,
            failure: None,
        })))
    }

    fn make_string(&self, value: &str) -> Result<Value, runtime::RuntimeError> {
        self.0.borrow_mut().runtime.make_string(value)
    }

    /// `value` boxed as an `<object>`, as an `<object>` parameter takes it.
    fn box_top(&self, value: &FunctionValue) -> Result<Value, runtime::RuntimeError> {
        let mut host = self.0.borrow_mut();
        let value = match value {
            FunctionValue::Integer(value) => Value::I64(*value),
            FunctionValue::Float(value) => Value::F64(*value),
            FunctionValue::I32(value) => Value::I32(*value),
            FunctionValue::U32(value) => Value::U32(*value),
            FunctionValue::SingleFloat(value) => Value::F32(*value),
            FunctionValue::Boolean(value) => Value::Bool(*value),
            FunctionValue::Character(value) => return Ok(InterlokoHost::box_top_character(*value)),
            FunctionValue::String(value) => host.runtime.make_string(value.as_str())?,
        };
        host.runtime.box_top_value(value)
    }

    /// The scalar a boxed `<object>` holds, when it holds one: a number,
    /// boolean, character or string.
    fn top_value(&self, value: &Value) -> Option<FunctionValue> {
        let host = self.0.borrow();
        Some(match host.runtime.unbox_top_value(value).ok()? {
            runtime::Unboxed::Value(Value::I64(value)) => FunctionValue::Integer(value),
            runtime::Unboxed::Value(Value::F64(value)) => FunctionValue::Float(value),
            runtime::Unboxed::Value(Value::F32(value)) => FunctionValue::SingleFloat(value),
            runtime::Unboxed::Value(Value::Bool(value)) => FunctionValue::Boolean(value),
            runtime::Unboxed::Character(value) => FunctionValue::Character(value),
            runtime::Unboxed::Value(object @ Value::Obj(_)) => {
                FunctionValue::String(host.runtime.string_text(&object).ok()?.to_string())
            }
            _ => return None,
        })
    }

    fn string_text(&self, value: &Value) -> Result<String, runtime::RuntimeError> {
        self.0
            .borrow()
            .runtime
            .string_text(value)
            .map(ToString::to_string)
    }

    fn failure(&self) -> Option<(String, HostFunctionFailure)> {
        self.0.borrow().failure.clone()
    }

    fn type_error_report(&self, condition: execution_tape::value::Obj) -> Option<TypeErrorReport> {
        self.0.borrow().runtime.type_error_report(condition)
    }

    fn no_applicable_method_report(
        &self,
        condition: execution_tape::value::Obj,
    ) -> Option<NoApplicableMethodReport> {
        self.0
            .borrow()
            .runtime
            .no_applicable_method_report(condition)
    }

    fn constant_cycle_report(
        &self,
        condition: execution_tape::value::Obj,
    ) -> Option<ConstantCycleReport> {
        self.0.borrow().runtime.constant_cycle_report(condition)
    }
}

impl RuntimeHost for SharedFunctionCallHost<'_> {
    fn with_runtime<R>(&mut self, f: impl FnOnce(&mut InterlokoHost) -> R) -> R {
        f(self.0.borrow_mut().runtime)
    }
}

impl Host for SharedFunctionCallHost<'_> {
    fn call(
        &mut self,
        symbol: &str,
        sig_hash: SigHash,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        context: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        self.0
            .borrow_mut()
            .call(symbol, sig_hash, args, rets, context)
    }
    fn is_synchronous(&self, symbol: &str, sig_hash: SigHash) -> bool {
        self.0.borrow().is_synchronous(symbol, sig_hash)
    }
    fn object_key(&self, object: execution_tape::value::Obj) -> Option<u64> {
        self.0.borrow().object_key(object)
    }
    fn convert_object(
        &self,
        object: execution_tape::value::Obj,
        to: execution_tape::program::HostTypeId,
    ) -> Option<execution_tape::value::Obj> {
        self.0.borrow().convert_object(object, to)
    }
    fn object_bytes<R>(
        &self,
        object: execution_tape::value::Obj,
        read: impl FnOnce(Option<&[u8]>) -> R,
    ) -> R {
        self.0.borrow().object_bytes(object, read)
    }
    fn object_field(&self, object: execution_tape::value::Obj, field: u32) -> Option<Value> {
        self.0.borrow().object_field(object, field)
    }
    fn set_object_field(
        &mut self,
        object: execution_tape::value::Obj,
        field: u32,
        value: Value,
    ) -> bool {
        self.0.borrow_mut().set_object_field(object, field, value)
    }
}

pub(super) struct FunctionCallHost<'a> {
    runtime: &'a mut InterlokoHost,
    functions: &'a [sem::HostFunction],
    handler: Option<&'a mut dyn HostFunctionHandler>,
    failure: Option<(String, HostFunctionFailure)>,
}

impl FunctionCallHost<'_> {
    fn fail(&mut self, name: &str, message: impl Into<String>) -> HostError {
        self.failure = Some((name.to_string(), HostFunctionFailure::new(message)));
        HostError::Failed
    }

    fn host_argument(
        &self,
        kind: sem::HostValueKind,
        value: ValueRef<'_>,
    ) -> Result<FunctionValue, HostFunctionFailure> {
        match (kind, value) {
            (sem::HostValueKind::Integer, ValueRef::I64(value)) => {
                Ok(FunctionValue::Integer(value))
            }
            (sem::HostValueKind::Float, ValueRef::F64(value)) => Ok(FunctionValue::Float(value)),
            (sem::HostValueKind::I32, ValueRef::I32(value)) => Ok(FunctionValue::I32(value)),
            (sem::HostValueKind::U32, ValueRef::U32(value)) => Ok(FunctionValue::U32(value)),
            (sem::HostValueKind::SingleFloat, ValueRef::F32(value)) => {
                Ok(FunctionValue::SingleFloat(value))
            }
            (sem::HostValueKind::Boolean, ValueRef::Bool(value)) => {
                Ok(FunctionValue::Boolean(value))
            }
            (sem::HostValueKind::String, ValueRef::Obj(value)) => self
                .runtime
                .string_text(&Value::Obj(value))
                .map(|value| FunctionValue::String(value.to_string()))
                .map_err(|_| {
                    HostFunctionFailure::new("string argument is not an Interloko string")
                }),
            _ => Err(HostFunctionFailure::new(
                "runtime argument does not match the declared scalar kind",
            )),
        }
    }

    fn host_result(
        &mut self,
        kind: sem::HostValueKind,
        value: FunctionValue,
    ) -> Result<Value, HostFunctionFailure> {
        match (kind, value) {
            (sem::HostValueKind::Integer, FunctionValue::Integer(value)) => Ok(Value::I64(value)),
            (sem::HostValueKind::Float, FunctionValue::Float(value)) => Ok(Value::F64(value)),
            (sem::HostValueKind::I32, FunctionValue::I32(value)) => Ok(Value::I32(value)),
            (sem::HostValueKind::U32, FunctionValue::U32(value)) => Ok(Value::U32(value)),
            (sem::HostValueKind::SingleFloat, FunctionValue::SingleFloat(value)) => {
                Ok(Value::F32(value))
            }
            (sem::HostValueKind::Boolean, FunctionValue::Boolean(value)) => Ok(Value::Bool(value)),
            (sem::HostValueKind::String, FunctionValue::String(value)) => self
                .runtime
                .make_string(value)
                .map_err(|_| HostFunctionFailure::new("string result could not enter the runtime")),
            (expected, actual) => Err(HostFunctionFailure::new(format!(
                "handler returned {}, expected {}",
                actual.kind(),
                host_value_kind_label(expected)
            ))),
        }
    }
}

impl Host for FunctionCallHost<'_> {
    /// Host functions run inline, and the runtime's imports as it says.
    fn is_synchronous(&self, symbol: &str, sig_hash: SigHash) -> bool {
        self.runtime.is_synchronous(symbol, sig_hash)
    }
    fn object_key(&self, object: execution_tape::value::Obj) -> Option<u64> {
        self.runtime.object_key(object)
    }
    fn convert_object(
        &self,
        object: execution_tape::value::Obj,
        to: execution_tape::program::HostTypeId,
    ) -> Option<execution_tape::value::Obj> {
        self.runtime.convert_object(object, to)
    }
    fn object_bytes<R>(
        &self,
        object: execution_tape::value::Obj,
        read: impl FnOnce(Option<&[u8]>) -> R,
    ) -> R {
        self.runtime.object_bytes(object, read)
    }
    fn object_field(&self, object: execution_tape::value::Obj, field: u32) -> Option<Value> {
        self.runtime.object_field(object, field)
    }
    fn set_object_field(
        &mut self,
        object: execution_tape::value::Obj,
        field: u32,
        value: Value,
    ) -> bool {
        self.runtime.set_object_field(object, field, &value)
    }
    fn call(
        &mut self,
        symbol: &str,
        sig_hash: SigHash,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        context: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        let Some(function) = self
            .functions
            .iter()
            .find(|function| function.name == symbol)
            .cloned()
        else {
            return self.runtime.call(symbol, sig_hash, args, rets, context);
        };
        if self.failure.is_some() {
            return Err(HostError::Failed);
        }
        if args.len() != function.param_kinds.len() || rets.len() != 1 {
            return Err(self.fail(
                symbol,
                "runtime host-call arity disagrees with its declaration",
            ));
        }
        let mut arguments = Vec::with_capacity(args.len());
        for (kind, value) in function
            .param_kinds
            .iter()
            .copied()
            .zip(args.iter().copied())
        {
            match self.host_argument(kind, value) {
                Ok(value) => arguments.push(value),
                Err(failure) => {
                    self.failure = Some((symbol.to_string(), failure));
                    return Err(HostError::Failed);
                }
            }
        }
        let Some(handler) = self.handler.as_deref_mut() else {
            return Err(self.fail(symbol, "no host-function handler was provided"));
        };
        let result = match handler.call(&function, &arguments) {
            Ok(result) => result,
            Err(failure) => {
                self.failure = Some((symbol.to_string(), failure));
                return Err(HostError::Failed);
            }
        };
        match self.host_result(function.result_kind, result) {
            Ok(result) => rets[0] = result,
            Err(failure) => {
                self.failure = Some((symbol.to_string(), failure));
                return Err(HostError::Failed);
            }
        }
        Ok(0)
    }
}

/// Whether the host's `argument` is one of the values of the type object
/// `ty`, a member of a union a parameter declares.
pub(super) fn function_value_in(
    module: &sem::Module,
    argument: &FunctionValue,
    ty: &sem::TypeObject,
) -> bool {
    let builtin = |kind| module.builtin_value_class(kind);
    let class = match argument {
        FunctionValue::Integer(_) | FunctionValue::I32(_) | FunctionValue::U32(_) => {
            builtin(sem::BuiltinValueClass::Integer)
        }
        FunctionValue::Float(_) => builtin(sem::BuiltinValueClass::DoubleFloat),
        FunctionValue::SingleFloat(_) => builtin(sem::BuiltinValueClass::SingleFloat),
        FunctionValue::Boolean(_) => builtin(sem::BuiltinValueClass::Boolean),
        FunctionValue::Character(_) => builtin(sem::BuiltinValueClass::Character),
        FunctionValue::String(_) => builtin(sem::BuiltinValueClass::String),
    };
    let integer = match argument {
        FunctionValue::Integer(value) => Some(*value),
        FunctionValue::I32(value) => Some(i64::from(*value)),
        FunctionValue::U32(value) => Some(i64::from(*value)),
        _ => None,
    };
    match ty {
        sem::TypeObject::Class(expected) => {
            class.is_some_and(|class| module.is_same_or_subclass(class, *expected))
        }
        sem::TypeObject::LimitedInteger { range, .. } => {
            integer.is_some_and(|value| range.contains(value))
        }
        sem::TypeObject::Singleton(sem::SingletonValue::Integer(expected)) => {
            integer == Some(*expected)
        }
        sem::TypeObject::Singleton(sem::SingletonValue::Boolean(expected)) => {
            matches!(argument, FunctionValue::Boolean(value) if value == expected)
        }
        sem::TypeObject::Union(members) => members
            .iter()
            .any(|member| function_value_in(module, argument, member)),
        sem::TypeObject::Subclass(_) => false,
    }
}

impl SessionArtifacts {
    /// Sets the limits later calls of these artifacts run under. A recorded
    /// run of `main` ([`Self::runtime_result`]) ran under the earlier
    /// limits, so it is dropped.
    pub fn set_run_limits(&mut self, limits: RunLimits) {
        if self.run_limits != limits {
            self.run_limits = limits;
            self.runtime_result = None;
            self.runtime_trace = None;
        }
    }

    /// Calls a direct function with typed scalar arguments and records an
    /// execution trace when `trace` requests one.
    ///
    /// This calm embedding surface passes and returns [`FunctionValue`]s:
    /// numbers, booleans, characters and strings. An `<object>` parameter
    /// takes any of them boxed, and an `<object>` result holding one is
    /// reported as it. Object handles and VM-owned storage do not cross the
    /// API boundary.
    /// Like every call, it is refused with
    /// [`FunctionCallError::CompilationFailed`] when compilation reported
    /// errors ([`Self::check_runnable`]).
    pub fn call_function(
        &self,
        function_name: &str,
        arguments: &[FunctionValue],
        trace: Option<ExecutionTraceDetail>,
    ) -> Result<FunctionCallOutcome, FunctionCallError> {
        let tape = self.runnable_tape()?;
        call_function(
            &self.sem,
            &self.host_registry,
            tape,
            &mut SessionRuntime::new(tape, self.run_limits),
            function_name,
            arguments,
            trace,
            CallServices::default(),
        )
    }

    /// Creates a runtime image for these artifacts that successive calls
    /// share; see [`SessionRuntime`]. Refused, like a call, when compilation
    /// reported errors ([`Self::check_runnable`]).
    pub fn runtime(&self) -> Result<SessionRuntime, FunctionCallError> {
        let tape = self.runnable_tape()?;
        Ok(SessionRuntime::new(tape, self.run_limits))
    }

    /// Calls a direct function while serving declared scalar host functions
    /// through `handler`.
    ///
    /// Host calls remain inside the bounded VM run. The handler should capture
    /// intent or answer a query; product authorization and durable mutation
    /// belong after this method returns successfully.
    pub fn call_function_with_host(
        &self,
        function_name: &str,
        arguments: &[FunctionValue],
        trace: Option<ExecutionTraceDetail>,
        handler: &mut dyn HostFunctionHandler,
    ) -> Result<FunctionCallOutcome, FunctionCallError> {
        let tape = self.runnable_tape()?;
        call_function(
            &self.sem,
            &self.host_registry,
            tape,
            &mut SessionRuntime::new(tape, self.run_limits),
            function_name,
            arguments,
            trace,
            CallServices {
                host_functions: Some(handler),
                chooser: None,
            },
        )
    }

    /// The compiled program as a code unit, when it may run.
    ///
    /// A chooser installs it into a suspended run with
    /// [`interloko_runtime::chooser::Choice::Install`] to hot-swap edited
    /// definitions under the frames that are still running. Like a call,
    /// it is refused with [`FunctionCallError::CompilationFailed`] when
    /// compilation reported errors (see [`Self::check_runnable`]), so an
    /// edit with errors, strict typing's included, is never installed.
    ///
    /// # Errors
    ///
    /// Returns [`FunctionCallError::CompilationFailed`] when compilation
    /// reported errors, and [`FunctionCallError::TapeUnavailable`] when no
    /// tape was emitted.
    pub fn code_unit(&self) -> Result<Arc<CodeUnit>, FunctionCallError> {
        self.runnable_tape().map(|tape| Arc::clone(&tape.code))
    }

    /// Checks that these artifacts' code may run: compilation reported no
    /// errors and emitted tape.
    ///
    /// Every error-severity diagnostic blocks running and installing, the
    /// way a semantic error leaves nothing to run: an error-severity typing
    /// finding, such as a strict definition's `typing.unproved-*` error or
    /// a finding a typing policy reports at `error`, blocks even though the
    /// code it reports on was lowered. Warnings never block. Calls,
    /// [`Self::runtime`], [`Self::code_unit`] and [`RuntimeMode::RunMain`]
    /// all apply this check.
    ///
    /// # Errors
    ///
    /// Returns [`FunctionCallError::CompilationFailed`] listing the errors,
    /// or [`FunctionCallError::TapeUnavailable`] when no tape was emitted.
    pub fn check_runnable(&self) -> Result<(), FunctionCallError> {
        self.runnable_tape().map(|_| ())
    }

    /// The tape to run, unless compilation errors block running.
    pub(super) fn runnable_tape(&self) -> Result<&tape::TapeModule, FunctionCallError> {
        let errors = self
            .diagnostics
            .iter()
            .enumerate()
            .filter(|(_, diagnostic)| diagnostic.is_error())
            .map(|(index, diagnostic)| (index, diagnostic.clone()))
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            return Err(FunctionCallError::CompilationFailed { errors });
        }
        self.tape.as_ref().ok_or(FunctionCallError::TapeUnavailable)
    }

    /// Calls a direct function with embedding services: declared host
    /// functions, and a chooser for conditions no handler accepts.
    ///
    /// The chooser runs while the signalling computation is suspended, before
    /// anything unwinds. Without one, such conditions end the call as
    /// [`FunctionCallError::UnhandledCondition`].
    pub fn call_function_with<'a>(
        &'a self,
        function_name: &str,
        arguments: &[FunctionValue],
        trace: Option<ExecutionTraceDetail>,
        services: CallServices<'a>,
    ) -> Result<FunctionCallOutcome, FunctionCallError> {
        let tape = self.runnable_tape()?;
        call_function(
            &self.sem,
            &self.host_registry,
            tape,
            &mut SessionRuntime::new(tape, self.run_limits),
            function_name,
            arguments,
            trace,
            services,
        )
    }

    /// Dumps the recorded runtime trace of `main`, when present.
    #[must_use]
    pub fn dump_execution_trace(&self) -> String {
        self.runtime_trace.as_ref().map_or_else(
            || match self.check_runnable() {
                Err(error @ FunctionCallError::CompilationFailed { .. }) => {
                    format!("execution trace unavailable: main did not run: {error}\n")
                }
                _ => "execution trace unavailable: traced execution was not requested\n".into(),
            },
            |trace| self.execution_trace_view(trace).render(),
        )
    }

    /// Reads `trace` through these artifacts, resolving tape functions to
    /// Interloko definitions and instruction spans to source positions.
    ///
    /// Meaning is attached only when these artifacts emitted the exact
    /// program the trace recorded; otherwise the view reports raw ids.
    #[must_use]
    pub fn execution_trace_view<'a>(&'a self, trace: &'a ExecutionTrace) -> ExecutionTraceView<'a> {
        ExecutionTraceView::new(
            trace,
            self.lowered.as_ref(),
            self.tape.as_ref(),
            &self.source.source,
        )
    }
}
