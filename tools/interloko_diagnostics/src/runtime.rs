//! Localized presentation for runtime and REPL call failures.

use std::fmt;

use interloko_compiler::diagnostic::{DiagnosticArg, DiagnosticCode, DiagnosticMessage};
use interloko_compiler::lower::LokoTrap;
use interloko_compiler::session::{
    ConstantCycleReport, FunctionCallError, NoApplicableMethodReport, RuntimeResult,
    TypeErrorReport, loko_trap,
};

use crate::{DiagnosticRenderError, DiagnosticRenderer};

impl DiagnosticRenderer<'_> {
    /// Renders a runtime result through the selected diagnostic catalog.
    ///
    /// Successful values retain the runtime's existing display form. Runtime
    /// failures use their stable diagnostic codes and structured report data.
    pub fn render_runtime(
        &mut self,
        result: &RuntimeResult,
    ) -> Result<String, DiagnosticRenderError> {
        if let RuntimeResult::Returned(value) = result {
            return Ok(format!("returned {value}"));
        }

        self.render_failure(RuntimeFailure::from_runtime(result))
    }

    /// Renders a REPL function-call error through its runtime diagnostic when
    /// one exists, and otherwise preserves the embedding error's display.
    pub fn render_call_error(
        &mut self,
        error: &FunctionCallError,
    ) -> Result<String, DiagnosticRenderError> {
        match RuntimeFailure::from_call_error(error) {
            Some(failure) => self.render_failure(failure),
            None => Ok(error.to_string()),
        }
    }

    fn render_failure(
        &mut self,
        failure: RuntimeFailure<'_>,
    ) -> Result<String, DiagnosticRenderError> {
        match failure {
            RuntimeFailure::MissingMain => {
                self.format_message(DiagnosticCode::RuntimeMissingMain, &[])
            }
            RuntimeFailure::MainHasParameters => {
                self.format_message(DiagnosticCode::RuntimeMainHasParameters, &[])
            }
            RuntimeFailure::Trap { condition, detail } => {
                let detail = if let Some(condition) = condition {
                    let id = match condition {
                        LokoTrap::MakeClassOutsideBound => "trap.make-class-outside-bound",
                        LokoTrap::MakeMissingInitKeyword => "trap.make-missing-init-keyword",
                        LokoTrap::StringStepMissing => "trap.string-step-missing",
                        LokoTrap::StackOverflowResumed => "trap.stack-overflow-resumed",
                    };
                    self.render_message(
                        &DiagnosticMessage::new(id).with_arg(DiagnosticArg::text("trap", detail)),
                    )?
                } else {
                    detail
                };
                self.format_message(
                    DiagnosticCode::RuntimeTrap,
                    &[DiagnosticArg::text("detail", detail)],
                )
            }
            RuntimeFailure::HostFunctionFailed { name, failure } => self.format_message(
                DiagnosticCode::RuntimeHostFunctionFailed,
                &[
                    DiagnosticArg::text("name", name),
                    DiagnosticArg::text("failure", failure.to_string()),
                ],
            ),
            RuntimeFailure::UnsupportedResult { function, declared } => self.format_message(
                DiagnosticCode::RuntimeUnsupportedResult,
                &[
                    DiagnosticArg::text("function", function),
                    DiagnosticArg::text("declared", declared),
                ],
            ),
            RuntimeFailure::UnhandledCondition {
                class,
                type_error,
                no_applicable_method,
                constant_cycle,
            } => {
                let report =
                    self.render_condition_report(type_error, no_applicable_method, constant_cycle)?;
                self.format_message(
                    DiagnosticCode::RuntimeUnhandledCondition,
                    &[
                        DiagnosticArg::text("class", class),
                        DiagnosticArg::text(
                            "has_report",
                            if report.is_some() { "yes" } else { "no" },
                        ),
                        DiagnosticArg::text("report", report.unwrap_or_default()),
                    ],
                )
            }
            RuntimeFailure::ExpiredExit => {
                self.format_message(DiagnosticCode::RuntimeExpiredExit, &[])
            }
            RuntimeFailure::Aborted => self.format_message(DiagnosticCode::RuntimeAborted, &[]),
            RuntimeFailure::Failed(detail) => self.format_message(
                DiagnosticCode::RuntimeFailed,
                &[DiagnosticArg::text("detail", detail)],
            ),
        }
    }

    fn render_condition_report(
        &mut self,
        type_error: Option<&TypeErrorReport>,
        no_applicable_method: Option<&NoApplicableMethodReport>,
        constant_cycle: Option<&ConstantCycleReport>,
    ) -> Result<Option<String>, DiagnosticRenderError> {
        // Only the report type and known type-error kinds select catalog IDs.
        // Program-defined codes are values, even when they name an existing entry.
        if let Some(report) = type_error {
            let args = [
                DiagnosticArg::id("code", &report.code),
                DiagnosticArg::text("expected", &report.expected),
                DiagnosticArg::id("site", &report.site),
                DiagnosticArg::text("value", &report.value),
            ];
            return match report.kind() {
                Some(kind) => self.format_message(DiagnosticCode::from(kind), &args),
                None => self.render_message(&DiagnosticMessage {
                    id: "type-error.custom",
                    args: args.into(),
                }),
            }
            .map(Some);
        }
        if let Some(report) = no_applicable_method {
            return self
                .format_message(
                    DiagnosticCode::DispatchNoApplicableMethod,
                    &[
                        DiagnosticArg::id("code", &report.code),
                        DiagnosticArg::text("generic", &report.generic),
                        DiagnosticArg::text("classes", report.argument_classes.join(", ")),
                        DiagnosticArg::text("arguments", report.arguments.join(", ")),
                    ],
                )
                .map(Some);
        }
        if let Some(report) = constant_cycle {
            return self
                .format_message(
                    DiagnosticCode::ConstantReadDuringInitialization,
                    &[
                        DiagnosticArg::id("code", &report.code),
                        DiagnosticArg::text("constant", &report.constant),
                        DiagnosticArg::text("reader", &report.reader),
                    ],
                )
                .map(Some);
        }
        Ok(None)
    }
}

enum RuntimeFailure<'a> {
    MissingMain,
    MainHasParameters,
    Trap {
        condition: Option<LokoTrap>,
        detail: String,
    },
    HostFunctionFailed {
        name: &'a str,
        failure: &'a dyn fmt::Display,
    },
    UnsupportedResult {
        function: &'a str,
        declared: &'a str,
    },
    UnhandledCondition {
        class: &'a str,
        type_error: Option<&'a TypeErrorReport>,
        no_applicable_method: Option<&'a NoApplicableMethodReport>,
        constant_cycle: Option<&'a ConstantCycleReport>,
    },
    ExpiredExit,
    Aborted,
    Failed(&'a str),
}

impl<'a> RuntimeFailure<'a> {
    fn from_runtime(result: &'a RuntimeResult) -> Self {
        match result {
            RuntimeResult::Returned(_) => unreachable!("successful results are handled first"),
            RuntimeResult::MissingMain => Self::MissingMain,
            RuntimeResult::MainHasParameters => Self::MainHasParameters,
            RuntimeResult::Trap { trap } => Self::Trap {
                condition: loko_trap(trap),
                detail: trap.to_string(),
            },
            RuntimeResult::HostFunctionFailed { name, failure } => {
                Self::HostFunctionFailed { name, failure }
            }
            RuntimeResult::UnsupportedResult { declared } => Self::UnsupportedResult {
                function: "main",
                declared,
            },
            RuntimeResult::UnhandledCondition {
                class,
                type_error,
                no_applicable_method,
                constant_cycle,
            } => Self::UnhandledCondition {
                class,
                type_error: type_error.as_deref(),
                no_applicable_method: no_applicable_method.as_deref(),
                constant_cycle: constant_cycle.as_deref(),
            },
            RuntimeResult::ExpiredExit => Self::ExpiredExit,
            RuntimeResult::Aborted => Self::Aborted,
            RuntimeResult::Failed { detail } => Self::Failed(detail),
        }
    }

    fn from_call_error(error: &'a FunctionCallError) -> Option<Self> {
        Some(match error {
            FunctionCallError::MissingFunction { name } if name == "main" => Self::MissingMain,
            FunctionCallError::ArgumentCountMismatch {
                name, actual: 0, ..
            } if name == "main" => Self::MainHasParameters,
            FunctionCallError::Trap { trap, .. } => Self::Trap {
                condition: loko_trap(trap),
                detail: trap.to_string(),
            },
            FunctionCallError::HostFunctionFailed { name, failure, .. } => {
                Self::HostFunctionFailed { name, failure }
            }
            FunctionCallError::UnsupportedResult { name, declared } => Self::UnsupportedResult {
                function: name,
                declared,
            },
            FunctionCallError::UnhandledCondition {
                class,
                type_error,
                no_applicable_method,
                constant_cycle,
                ..
            } => Self::UnhandledCondition {
                class,
                type_error: type_error.as_deref(),
                no_applicable_method: no_applicable_method.as_deref(),
                constant_cycle: constant_cycle.as_deref(),
            },
            FunctionCallError::ExpiredExit { .. } => Self::ExpiredExit,
            FunctionCallError::Aborted { .. } => Self::Aborted,
            FunctionCallError::RuntimeFailed { detail, .. } => Self::Failed(detail),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use interloko_compiler::sem::{ClassId, TypeObject};
    use interloko_compiler::session::{
        ConstantCycleReport, FunctionCallError, NoApplicableMethodReport, RuntimeResult,
        TypeErrorReport,
    };

    use crate::DiagnosticCatalog;

    fn type_error(code: &str) -> TypeErrorReport {
        TypeErrorReport {
            code: code.into(),
            expected: "<circle>".into(),
            expected_type: TypeObject::Class(ClassId(1)),
            site: "typing:def0000000000001:s0".into(),
            value: "{<square>}".into(),
        }
    }

    #[test]
    fn runtime_messages_render_in_english_with_details() {
        let catalog = DiagnosticCatalog::english().expect("English catalog loads");
        let mut renderer = catalog.renderer().expect("renderer initializes");
        let failed = RuntimeResult::Failed {
            detail: "unsupported status Future".into(),
        };
        assert_eq!(
            renderer.render_runtime(&failed).unwrap(),
            "runtime failed: unsupported status Future"
        );
        let unhandled = RuntimeResult::UnhandledCondition {
            class: "<type-error>".into(),
            type_error: Some(Box::new(type_error("type-error.cast"))),
            no_applicable_method: None,
            constant_cycle: None,
        };
        assert_eq!(
            renderer.render_runtime(&unhandled).unwrap(),
            "unhandled condition <type-error>: type-error.cast: {<square>} is not of type <circle> at typing:def0000000000001:s0"
        );

        let failed_send = RuntimeResult::UnhandledCondition {
            class: "<no-applicable-method>".into(),
            type_error: None,
            no_applicable_method: Some(Box::new(NoApplicableMethodReport {
                code: "dispatch.no-applicable-method".into(),
                generic: "area".into(),
                arguments: vec!["{<square>}".into()],
                argument_classes: vec!["<square>".into()],
            })),
            constant_cycle: None,
        };
        assert_eq!(
            renderer.render_runtime(&failed_send).unwrap(),
            "unhandled condition <no-applicable-method>: dispatch.no-applicable-method: no method of area applies to (<square>), called with ({<square>})"
        );
    }

    #[test]
    fn runtime_messages_use_pseudo_catalog_and_keep_custom_reports_safe() {
        let catalog = DiagnosticCatalog::pseudo().expect("pseudo catalog loads");
        let mut renderer = catalog.renderer().expect("renderer initializes");
        let unhandled = RuntimeResult::UnhandledCondition {
            class: "<type-error>".into(),
            type_error: Some(Box::new(type_error("runtime.aborted"))),
            no_applicable_method: None,
            constant_cycle: None,
        };
        let rendered = renderer.render_runtime(&unhandled).unwrap();
        assert_eq!(
            rendered,
            "[ps] unhandled condition <type-error>: [ps] runtime.aborted: {<square>} not of type <circle> at typing:def0000000000001:s0"
        );
    }

    #[test]
    fn unhandled_condition_without_report_has_no_separator() {
        let catalog = DiagnosticCatalog::english().unwrap();
        let unhandled = RuntimeResult::UnhandledCondition {
            class: "<custom>".into(),
            type_error: None,
            no_applicable_method: None,
            constant_cycle: None,
        };
        assert_eq!(
            catalog
                .renderer()
                .unwrap()
                .render_runtime(&unhandled)
                .unwrap(),
            "unhandled condition <custom>"
        );
    }

    #[test]
    fn call_errors_reuse_runtime_localization_or_preserve_embedding_display() {
        let catalog = DiagnosticCatalog::english().expect("English catalog loads");
        let mut renderer = catalog.renderer().expect("renderer initializes");
        let runtime_failure = FunctionCallError::UnhandledCondition {
            class: "<constant-cycle-error>".into(),
            type_error: None,
            no_applicable_method: None,
            constant_cycle: Some(Box::new(ConstantCycleReport {
                code: "constant.read-during-initialization".into(),
                constant: "$x".into(),
                reader: "twice".into(),
            })),
            trace: None,
        };
        assert_eq!(
            renderer.render_call_error(&runtime_failure).unwrap(),
            "unhandled condition <constant-cycle-error>: constant.read-during-initialization: `$x` was read while its own initializer was running (via `twice`)"
        );

        let embedding_failure = FunctionCallError::MissingFunction {
            name: "not-main".into(),
        };
        assert_eq!(
            renderer.render_call_error(&embedding_failure).unwrap(),
            embedding_failure.to_string()
        );

        let main_parameters = FunctionCallError::ArgumentCountMismatch {
            name: "main".into(),
            expected: 1,
            actual: 0,
        };
        assert_eq!(
            renderer.render_call_error(&main_parameters).unwrap(),
            "main has parameters"
        );
    }

    #[cfg(feature = "toml")]
    #[test]
    fn runtime_messages_use_catalog_overrides() {
        let catalog = DiagnosticCatalog::from_toml_source(
            "runtime-override",
            r#"
[messages]
"runtime.failed" = "OVERRIDE: { $detail }"
"#,
        )
        .expect("override catalog compiles");
        let mut renderer = catalog.renderer().expect("renderer initializes");
        let failed = RuntimeResult::Failed {
            detail: "the runtime stopped".into(),
        };
        assert_eq!(
            renderer.render_runtime(&failed).unwrap(),
            "OVERRIDE: the runtime stopped"
        );
    }
}
