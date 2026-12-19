use alloc::format;
use alloc::sync::Arc;

use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
use execution_tape::value::Value;
use execution_tape::vm::{Limits, Trap, TrapInfo, TurnOptions, Vm};

use crate::identity::{ArtifactKey, DefinitionId, DefinitionKind};
use crate::syntax::{CstKind, Span, TokenKind};
use interloko_runtime::chooser::{ConditionChooser, ReportUnhandled};
use interloko_runtime::code::CodeUnit;
use interloko_runtime::control::ControlFault;
use interloko_runtime::driver::{self, Installed, RunFailure, RuntimeHost};
use interloko_runtime::{self as runtime, InterlokoHost};

use super::dispatch::explain_dispatch_site;
use super::execution::ParkedVm;
use super::incremental::artifacts_for_mode;
use super::*;

#[test]
fn diagnostic_fingerprints_distinguish_message_structure_and_note_arguments() {
    use crate::diagnostic::{DiagnosticArg, DiagnosticArgValue, DiagnosticMessage};
    use crate::identity::StableIdBuilder;

    let fingerprint = |diagnostic| {
        let mut builder = StableIdBuilder::new(0);
        super::incremental::mix_diagnostics(&mut builder, &[diagnostic]);
        builder.finish()
    };
    let base = Diagnostic::error(Span::new(0, 0), DiagnosticCode::SyntaxExpectedToken);
    let choices = DiagnosticArgValue::Alternatives(alloc::vec![
        DiagnosticArgValue::Text("a".into()),
        DiagnosticArgValue::Text("b".into())
    ]);
    let text = base
        .clone()
        .with_arg(DiagnosticArg::text("expected", choices.render()));
    let structured = base
        .clone()
        .with_arg(DiagnosticArg::new("expected", choices));
    assert_ne!(fingerprint(text), fingerprint(structured));

    let note = |reason| {
        DiagnosticMessage::new("note.because").with_arg(DiagnosticArg::text("reason", reason))
    };
    assert_ne!(
        fingerprint(base.clone().with_note(note("x"))),
        fingerprint(base.with_note(note("y")))
    );
}

#[test]
fn internal_lowering_failures_reach_the_session_diagnostics() {
    let mut artifacts = CompilerSession::compile_source(
        "ice.loko",
        "define function main()\n  if (#t) 1 else 2 end\nend;",
        RuntimeMode::CompileOnly,
    );
    assert!(!artifacts.has_errors());
    assert!(!artifacts.emission_failed());
    // Break an invariant semantic analysis guarantees, so lowering fails
    // on a program the earlier stages accepted.
    let sem::Expr::If { condition, .. } = &mut artifacts.sem.functions[0].body.result else {
        panic!("main is an if");
    };
    let span = condition.span();
    **condition = sem::Expr::ConstI64 { value: 1, span };
    let lower_error = lower::lower(&artifacts.sem, &artifacts.typing, lower::CodegenPolicy::Off)
        .expect_err("lowering fails");

    let diagnostics =
        aggregate_diagnostics(&artifacts.sem, &artifacts.typing, Some(&lower_error), None);
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("expected one diagnostic, got {diagnostics:?}");
    };
    assert!(diagnostic.is_error());
    assert_eq!(diagnostic.code, DiagnosticCode::LowerInvalidSemantic);
    assert_eq!(diagnostic.span, artifacts.sem.functions[0].span);

    artifacts.lowered = None;
    artifacts.tape = None;
    artifacts.lower_error = Some(lower_error);
    assert!(artifacts.emission_failed());
    // Re-deriving diagnostics keeps the failure.
    let artifacts = artifacts.with_typing_config(typing::TypingConfig::default());
    assert!(artifacts.has_errors());
    assert_eq!(artifacts.diagnostics, diagnostics);
}

/// `SessionArtifacts` is moved, cloned and returned by value through the
/// compiler and the REPL, and an unoptimized frame keeps a separate slot
/// for each such temporary. When the invalidation tracker sat inline it
/// was 11 KiB, and the REPL's break-loop edit overflowed the 1 MiB main
/// stack on Windows. Large parts belong behind a pointer.
#[test]
fn session_artifacts_stay_small_enough_to_move_by_value() {
    let size = core::mem::size_of::<SessionArtifacts>();
    assert!(
        size <= 4 * 1024,
        "SessionArtifacts is {size} bytes; box the field that grew"
    );
}

fn run_scalar(
    artifacts: &SessionArtifacts,
    name: &str,
) -> Result<FunctionValue, FunctionCallError> {
    artifacts
        .call_function(name, &[], None)
        .map(|outcome| outcome.value)
}

const AREA: &str = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                        define generic area(x);\n\
                        define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                        define function main()\n  area(make(<circle>, radius: 10))\nend;";
const SIMPLE_MAIN: &str = "define function main()\n  42\nend";

fn eop_object<'a>(objects: &'a [EnvironmentObject], id: &str) -> &'a EnvironmentObject {
    objects
        .iter()
        .find(|object| object.id.as_str() == id)
        .expect("environment object should exist")
}

fn doc_lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_string()).collect()
}

fn class_id(artifacts: &SessionArtifacts, name: &str) -> sem::ClassId {
    artifacts
        .sem
        .classes
        .iter()
        .find(|class| class.name == name)
        .map(|class| class.id)
        .expect("class should exist")
}

fn method_for_class(artifacts: &SessionArtifacts, name: &str) -> sem::MethodId {
    let class = class_id(artifacts, name);
    artifacts
        .sem
        .methods
        .iter()
        .find(|method| method.specializer == class)
        .map(|method| method.id)
        .expect("method should exist")
}

#[test]
fn runtime_result_display_preserves_trap_details() {
    let result = RuntimeResult::Trap {
        trap: TrapInfo {
            unit: execution_tape::value::UnitId(0),
            func: execution_tape::value::FuncId(3),
            pc: execution_tape::program::Pc(11),
            span_id: Some(execution_tape::program::SpanId::new(17)),
            trap: execution_tape::vm::Trap::HostCallFailed {
                symbol: "interloko.slot_get".into(),
                sig_hash: execution_tape::host::SigHash(456),
                error: execution_tape::host::HostError::Failed,
            },
        },
    };
    let rendered = format!("{result}");

    assert!(rendered.contains("trap at u0:f3 pc=11 span=17"));
    assert!(rendered.contains("host_call=interloko.slot_get"));
    assert!(rendered.contains("sig_hash=456"));
    assert!(rendered.contains("host call failed"));
}

#[test]
fn execution_trace_view_only_resolves_the_recorded_program() {
    let traced = CompilerSession::compile_source(
        "area.loko",
        AREA,
        RuntimeMode::RunMainTraced {
            detail: ExecutionTraceDetail::Boundaries,
        },
    );
    let trace = traced.runtime_trace.as_ref().expect("trace was requested");
    let shared = artifacts_for_mode(
        &traced,
        RuntimeMode::RunMainTraced {
            detail: ExecutionTraceDetail::Boundaries,
        },
    );
    assert!(shared.execution_trace_view(trace).is_resolved());

    let recompiled = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::RunMain);
    let foreign = recompiled.execution_trace_view(trace);
    assert!(!foreign.is_resolved());
    let entry = foreign.entry().expect("entry was captured");
    assert!(entry.name().is_none());
    assert!(foreign.render().contains(&format!(
        "invocation: u{}:f{}",
        entry.id().unit,
        entry.id().func
    )));
}

#[test]
fn environment_affordance_names_are_stable() {
    let names = [
        (EnvironmentAffordance::Inspect, "inspect"),
        (EnvironmentAffordance::DumpSyntax, "dump-syntax"),
        (EnvironmentAffordance::DumpAst, "dump-ast"),
        (EnvironmentAffordance::DumpSem, "dump-sem"),
        (EnvironmentAffordance::DumpMop, "dump-mop"),
        (EnvironmentAffordance::DumpEop, "dump-eop"),
        (EnvironmentAffordance::DumpLowered, "dump-lowered"),
        (EnvironmentAffordance::DumpTape, "dump-tape"),
        (EnvironmentAffordance::ShowDispatch, "show-dispatch"),
        (
            EnvironmentAffordance::ShowRuntimeLayout,
            "show-runtime-layout",
        ),
        (EnvironmentAffordance::ShowDependencies, "show-dependencies"),
        (
            EnvironmentAffordance::ShowDocumentation,
            "show-documentation",
        ),
        (EnvironmentAffordance::ShowAccessor, "show-accessor"),
        (EnvironmentAffordance::ShowSlot, "show-slot"),
        (EnvironmentAffordance::Run, "run"),
        (EnvironmentAffordance::EditBody, "edit-body"),
        (EnvironmentAffordance::AddMethod, "add-method"),
        (EnvironmentAffordance::Artifacts, "artifacts"),
        (EnvironmentAffordance::Diff, "diff"),
        (EnvironmentAffordance::OpenSource, "open-source"),
        (EnvironmentAffordance::DumpArtifacts, "dump-artifacts"),
        (EnvironmentAffordance::ShowSlots, "show-slots"),
        (
            EnvironmentAffordance::ShowGrammarStack,
            "show-grammar-stack",
        ),
        (EnvironmentAffordance::ShowGrammars, "show-grammars"),
        (EnvironmentAffordance::ShowDirectRules, "show-direct-rules"),
        (
            EnvironmentAffordance::ShowEffectiveRules,
            "show-effective-rules",
        ),
        (EnvironmentAffordance::ShowActivations, "show-activations"),
        (EnvironmentAffordance::ShowGrammarRule, "show-grammar-rule"),
        (EnvironmentAffordance::ShowExpression, "show-expression"),
        (EnvironmentAffordance::ShowAction, "show-action"),
        (EnvironmentAffordance::ShowCaptures, "show-captures"),
        (
            EnvironmentAffordance::ShowActionOutput,
            "show-action-output",
        ),
        (EnvironmentAffordance::ShowParseTrace, "show-parse-trace"),
        (
            EnvironmentAffordance::ShowParserShadow,
            "show-parser-shadow",
        ),
        (
            EnvironmentAffordance::ShowGrammarRegistry,
            "show-grammar-registry",
        ),
        (
            EnvironmentAffordance::ShowGrammarExtension,
            "show-grammar-extension",
        ),
        (EnvironmentAffordance::ShowTyping, "show-typing"),
        (EnvironmentAffordance::ShowTypes, "show-types"),
        (EnvironmentAffordance::ShowDependents, "show-dependents"),
        (EnvironmentAffordance::SetTypingPolicy, "set-typing-policy"),
        (
            EnvironmentAffordance::SetCodegenPolicy,
            "set-codegen-policy",
        ),
        (EnvironmentAffordance::Annotate, "annotate"),
        (
            EnvironmentAffordance::PreviewAnnotation,
            "preview-annotation",
        ),
        (EnvironmentAffordance::PreviewStrict, "preview-strict"),
        (EnvironmentAffordance::PreviewFix, "preview-fix"),
        (EnvironmentAffordance::ApplyFix, "apply-fix"),
        (EnvironmentAffordance::ShowClaims, "show-claims"),
    ];

    let all = EnvironmentAffordance::all();
    assert_eq!(all.len(), names.len());
    for (affordance, name) in names {
        assert_eq!(affordance.as_str(), name);
        assert_eq!(EnvironmentAffordance::from_name(name), Some(affordance));
        assert!(all.contains(&affordance));
    }
    assert_eq!(EnvironmentAffordance::from_name("bogus"), None);
}

#[test]
fn session_reports_top_level_form_spans_from_syntax() {
    let source = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define generic area(x :: <object>) => <integer>;\n\
                      define method area(c :: <circle>) => <integer>\n  c.radius\nend\n\
                      define function main()\n  1\nend\n";
    let artifacts = CompilerSession::compile_source("forms.loko", source, RuntimeMode::CompileOnly);

    let forms = artifacts.top_level_forms();
    assert_eq!(
        forms.iter().map(|form| form.kind).collect::<Vec<_>>(),
        Vec::from([
            TopLevelFormKind::Class,
            TopLevelFormKind::Generic,
            TopLevelFormKind::Method,
            TopLevelFormKind::Function,
        ])
    );
    for form in &forms {
        assert!(
            artifacts
                .grammar_parse
                .provenance
                .applications
                .iter()
                .any(|application| application.span == form.span),
            "missing rule application for {form:?}"
        );
    }
    assert_eq!(
        &artifacts.syntax.source[forms[0].span.start..forms[0].span.end],
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;"
    );
    assert_eq!(
        &artifacts.syntax.source[forms[1].span.start..forms[1].span.end],
        "define generic area(x :: <object>) => <integer>;"
    );
    assert_eq!(
        &artifacts.syntax.source[forms[2].span.start..forms[2].span.end],
        "define method area(c :: <circle>) => <integer>\n  c.radius\nend"
    );
    assert_eq!(
        &artifacts.syntax.source[forms[3].span.start..forms[3].span.end],
        "define function main()\n  1\nend"
    );
}

#[test]
fn session_reports_unified_source_forms_for_base_and_staged_inputs() {
    let source = "// grammar-activate: records\n\
                      // staged-loko: records\n\
                      record circle\n\
                        radius: <integer>\n\
                      end\n\
                      // end-staged-loko\n\
                      define function main()\n\
                        1\n\
                      end\n";
    let artifacts =
        CompilerSession::compile_source("source-forms.loko", source, RuntimeMode::CompileOnly);
    let forms = artifacts.source_forms();

    assert!(forms.iter().any(|form| form.id == "form:f0"
        && form.kind == SourceFormKind::Function
        && form.origin == SourceFormOrigin::BaseCst));
    let staged = forms
        .iter()
        .find(|form| form.id == "staged-form:r0/f0")
        .expect("staged records form");
    assert_eq!(staged.kind, SourceFormKind::FrontendClass);
    assert_eq!(
        staged.origin,
        SourceFormOrigin::StagedGrammar {
            region: "r0".to_string(),
            form_index: 0,
        }
    );
    assert!(
        staged
            .rule_applications
            .iter()
            .any(|application| application.rule_name == "record-definition")
    );
    assert!(
        staged
            .produced_object_ids
            .iter()
            .any(|id| id.starts_with("class:c"))
    );
    assert!(staged.produced_object_ids.iter().all(|id| id != "class:c0"));
}

#[test]
fn session_projects_constant_source_forms_and_environment_objects() {
    let source = "define constant $answer = 42;\n\
                      define function main()\n  $answer\nend\n";
    let artifacts = CompilerSession::compile_source("constant.loko", source, RuntimeMode::RunMain);

    assert!(matches!(
        artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(42)))
    ));
    let forms = artifacts.source_forms();
    let constant_form = forms
        .iter()
        .find(|form| form.kind == SourceFormKind::Constant)
        .expect("constant source form");
    assert!(
        constant_form
            .produced_object_ids
            .iter()
            .any(|id| id == "constant:k0")
    );

    let constant = artifacts
        .environment_objects()
        .into_iter()
        .find(|object| object.id.as_str() == "constant:k0")
        .expect("constant object");
    assert_eq!(constant.kind, EnvironmentKind::Constant);
    assert_eq!(
        constant.source.definition,
        Some(artifacts.sem.constants[0].definition)
    );
    assert!(
        constant
            .artifacts
            .keys
            .iter()
            .any(|key| key.kind == crate::identity::ArtifactKind::Bind)
    );
}

#[test]
fn session_attaches_doc_comments_to_source_forms_and_eop_objects() {
    let source = "/// Circle docs\n\
                      /// Carries a radius.\n\
                      define class <circle> (<object>)\nend;\n\
                      /// Area dispatcher.\n\
                      define generic area(x :: <object>) => <integer>;\n\
                      // ordinary comments do not attach\n\
                      /// Area method.\n\
                      define method area(x :: <object>) => <integer>\n  1\nend\n\
                      /// Helper function.\n\
                      define function helper()\n  2\nend\n\
                      /// Answer constant.\n\
                      define constant $answer = 42;\n";
    let artifacts = CompilerSession::compile_source("docs.loko", source, RuntimeMode::CompileOnly);
    let forms = artifacts.source_forms();

    let assert_form_docs = |kind, lines: &[&str]| {
        let form = forms
            .iter()
            .find(|form| form.kind == kind)
            .expect("source form should exist");
        assert_eq!(form.doc_comments, doc_lines(lines));
    };
    assert_form_docs(SourceFormKind::Class, &["Circle docs", "Carries a radius."]);
    assert_form_docs(SourceFormKind::Generic, &["Area dispatcher."]);
    assert_form_docs(SourceFormKind::Method, &["Area method."]);
    assert_form_docs(SourceFormKind::Function, &["Helper function."]);
    assert_form_docs(SourceFormKind::Constant, &["Answer constant."]);

    let objects = artifacts.environment_objects();
    assert_eq!(
        eop_object(&objects, "class:c1").documentation.lines,
        doc_lines(&["Circle docs", "Carries a radius."])
    );
    assert_eq!(
        eop_object(&objects, "generic:g0").documentation.lines,
        doc_lines(&["Area dispatcher."])
    );
    assert_eq!(
        eop_object(&objects, "method:m0").documentation.lines,
        doc_lines(&["Area method."])
    );
    assert_eq!(
        eop_object(&objects, "function:f0").documentation.lines,
        doc_lines(&["Helper function."])
    );
    assert!(
        eop_object(&objects, "function:f0")
            .affordances
            .contains(EnvironmentAffordance::ShowDocumentation)
    );
    assert_eq!(
        eop_object(&objects, "constant:k0").documentation.lines,
        doc_lines(&["Answer constant."])
    );

    let eop = artifacts
        .dump_environment_object_stage("function:f0", DumpStage::Eop)
        .expect("function eop dump");
    assert!(eop.contains("documentation:"));
    assert!(eop.contains("[Helper function.]"));
}

#[test]
fn documentation_comments_normalize_windows_line_endings() {
    let artifacts = CompilerSession::compile_source(
        "windows-docs.loko",
        "/// Helper docs\r\ndefine function helper() 1 end;\r\n",
        RuntimeMode::CompileOnly,
    );
    let object = artifacts
        .environment_objects()
        .into_iter()
        .find(|object| object.id.as_str() == "function:f0")
        .unwrap();
    assert_eq!(object.documentation.lines, doc_lines(&["Helper docs"]));
    assert!(
        artifacts
            .dump_stage(DumpStage::Eop)
            .contains("documentation [Helper docs]")
    );
}

#[test]
fn session_answers_syntax_tooling_queries_by_span() {
    let source = "define function main()\n  40 + 2\nend\n";
    let artifacts =
        CompilerSession::compile_source("tooling.loko", source, RuntimeMode::CompileOnly);
    let expression_start = source.find("40 + 2").expect("expression text present");
    let expression_span = Span::new(expression_start, expression_start + "40 + 2".len());

    let parse_artifact = artifacts.frontend_parse_artifact();
    assert_eq!(parse_artifact.source_file, artifacts.source.id);
    assert!(parse_artifact.parse_tree.is_some());

    let nodes = artifacts.syntax_nodes_containing_span(expression_span);
    assert_eq!(nodes.first().map(|node| node.kind), Some(CstKind::Root));
    assert!(
        nodes
            .iter()
            .any(|node| node.kind == CstKind::Function && node.depth == 1)
    );
    assert!(nodes.iter().any(|node| node.kind == CstKind::BinaryExpr));

    let tokens = artifacts.syntax_tokens_intersecting_span(expression_span);
    assert_eq!(
        tokens
            .iter()
            .map(|token| (token.kind, token.text.as_str()))
            .collect::<Vec<_>>(),
        Vec::from([
            (TokenKind::Number, "40"),
            (TokenKind::Plus, "+"),
            (TokenKind::Number, "2"),
        ])
    );

    let cursor = Span::new(expression_start, expression_start);
    let cursor_tokens = artifacts.syntax_tokens_intersecting_span(cursor);
    assert_eq!(cursor_tokens.len(), 1);
    assert_eq!(cursor_tokens[0].text, "40");

    let applications = artifacts.grammar_rule_applications_containing_span(expression_span);
    assert_eq!(
        applications
            .first()
            .map(|application| application.rule_name.as_str()),
        Some("body")
    );
    assert!(
        applications
            .iter()
            .any(|application| application.rule_name == "function-definition")
    );

    let view = artifacts.parse_view_for_span(expression_span);
    assert_eq!(view.span, expression_span);
    assert_eq!(view.nodes, nodes);
    assert_eq!(view.tokens, tokens);
    assert!(
        view.rule_applications
            .iter()
            .any(|application| application.rule_name == "body")
    );
    assert!(
        view.rule_applications
            .iter()
            .any(|application| application.rule_name == "function-definition")
    );
    assert!(view.diagnostics.is_empty());
}

#[test]
fn session_answers_trivia_tooling_queries_by_span() {
    let source = "define function main()\n  let x = 1; // trailing\n  /// body comment\n  x\nend\n";
    let artifacts =
        CompilerSession::compile_source("trivia.loko", source, RuntimeMode::CompileOnly);
    assert!(
        artifacts.diagnostics.is_empty(),
        "comments should parse as trivia: {:?}",
        artifacts.diagnostics
    );

    let doc_start = source
        .find("/// body comment")
        .expect("doc comment present");
    let doc_span = Span::new(doc_start, doc_start + "/// body comment".len());
    assert!(
        artifacts
            .syntax_tokens_intersecting_span(doc_span)
            .is_empty()
    );

    let trivia = artifacts.syntax_trivia_intersecting_span(doc_span);
    assert_eq!(
        trivia
            .iter()
            .map(|token| (token.kind, token.text.as_str()))
            .collect::<Vec<_>>(),
        Vec::from([(TokenKind::DocComment, "/// body comment")])
    );

    let view = artifacts.parse_view_for_span(doc_span);
    assert!(view.tokens.is_empty());
    assert_eq!(view.trivia, trivia);
    assert!(view.nodes.iter().any(|node| node.kind == CstKind::Function));
}

#[test]
fn syntax_tooling_preserves_keyword_context_roles() {
    let source = "define class <circle> (<object>)\n  slot radius :: <integer>, required-init-keyword: r:;\nend;\n\
                      define function main()\n  let keyword = fallback:;\n  make(<circle>, r: 1)\nend";
    let artifacts =
        CompilerSession::compile_source("keyword-roles.loko", source, RuntimeMode::CompileOnly);

    let expression_keyword_start = source
        .find("fallback:")
        .expect("expression keyword symbol present");
    let expression_keyword_span = Span::new(
        expression_keyword_start,
        expression_keyword_start + "fallback:".len(),
    );
    let expression_keyword_nodes = artifacts.syntax_nodes_containing_span(expression_keyword_span);
    assert!(
        expression_keyword_nodes
            .iter()
            .any(|node| node.kind == CstKind::KeywordExpr)
    );
    assert!(
        artifacts
            .grammar_rule_applications_containing_span(expression_keyword_span)
            .iter()
            .any(|application| application.rule_name == "keyword-symbol")
    );

    let slot_keyword_context = source
        .find("required-init-keyword: r:")
        .expect("slot keyword option present");
    let slot_keyword_start = slot_keyword_context + "required-init-keyword: ".len();
    let slot_keyword_span = Span::new(slot_keyword_start, slot_keyword_start + "r:".len());
    let slot_keyword_nodes = artifacts.syntax_nodes_containing_span(slot_keyword_span);
    assert!(
        slot_keyword_nodes
            .iter()
            .any(|node| node.kind == CstKind::SlotKeyword)
    );
    assert!(
        artifacts
            .grammar_rule_applications_containing_span(slot_keyword_span)
            .iter()
            .any(|application| application.rule_name == "slot-keyword")
    );

    let argument_keyword_start = source.rfind("r: 1").expect("argument keyword present");
    let argument_keyword_span =
        Span::new(argument_keyword_start, argument_keyword_start + "r:".len());
    let argument_keyword_nodes = artifacts.syntax_nodes_containing_span(argument_keyword_span);
    assert!(
        argument_keyword_nodes
            .iter()
            .any(|node| node.kind == CstKind::ArgumentKeyword)
    );
    assert!(
        artifacts
            .grammar_rule_applications_containing_span(argument_keyword_span)
            .iter()
            .any(|application| application.rule_name == "argument-keyword")
    );
}

#[test]
fn syntax_tooling_preserves_name_and_type_context_roles() {
    let source = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define function main(c :: class <circle>) => <integer>\n  let r :: <integer> = 1;\n  let t = <circle>;\n  make(<circle>, radius: r).radius\nend";
    let artifacts =
        CompilerSession::compile_source("name-type-roles.loko", source, RuntimeMode::CompileOnly);

    let assert_role = |start: usize, text: &str, kind: CstKind, rule_name: &str| {
        let span = Span::new(start, start + text.len());
        let nodes = artifacts.syntax_nodes_containing_span(span);
        assert!(
            nodes.iter().any(|node| node.kind == kind),
            "expected {kind:?} for `{text}`"
        );
        assert!(
            artifacts
                .grammar_rule_applications_containing_span(span)
                .iter()
                .any(|application| application.rule_name == rule_name),
            "expected rule `{rule_name}` for `{text}`"
        );
    };

    assert_role(
        source.find("<circle>").expect("class name"),
        "<circle>",
        CstKind::TypeDefinitionName,
        "type-definition-name",
    );
    assert_role(
        source.find("<object>").expect("superclass"),
        "<object>",
        CstKind::SuperclassType,
        "superclass-type",
    );
    assert_role(
        source.find("slot radius").expect("slot") + "slot ".len(),
        "radius",
        CstKind::SlotName,
        "slot-name",
    );
    assert_role(
        source.find("function main").expect("function") + "function ".len(),
        "main",
        CstKind::ValueDefinitionName,
        "value-definition-name",
    );
    assert_role(
        source.find("(c ::").expect("parameter") + "(".len(),
        "c",
        CstKind::ParameterName,
        "parameter-name",
    );
    assert_role(
        source
            .find("(c :: class <circle>")
            .expect("class object annotation")
            + "(c :: class ".len(),
        "<circle>",
        CstKind::ClassObjectAnnotationType,
        "class-object-annotation-type",
    );
    assert_role(
        source.find("=> <integer>").expect("result annotation") + "=> ".len(),
        "<integer>",
        CstKind::AnnotationType,
        "annotation-type",
    );
    assert_role(
        source.find("let r").expect("let") + "let ".len(),
        "r",
        CstKind::LetName,
        "let-name",
    );
    assert_role(
        source.find("let t = <circle>").expect("type expression") + "let t = ".len(),
        "<circle>",
        CstKind::ExpressionTypeName,
        "expression-type-name",
    );
    assert_role(
        source.find("make(<circle>").expect("call name"),
        "make",
        CstKind::CallName,
        "call-name",
    );
    assert_role(
        source.rfind(".radius").expect("member") + ".".len(),
        "radius",
        CstKind::MemberName,
        "member-name",
    );
}

#[test]
fn syntax_tooling_connects_spans_to_list_pattern_metadata() {
    let source = "define function main(x, y) => (<integer>, <integer>)\n  let values = #[1, 2];\n  add(x, y)\nend";
    let artifacts =
        CompilerSession::compile_source("list-patterns.loko", source, RuntimeMode::CompileOnly);

    let rule_data_for_span = |span: Span, rule_name: &str| {
        // This is the intended lookup path for tooling: source span ->
        // effective rule application -> selected direct rule -> rule
        // source data, where `list-patterns` lives.
        let application = artifacts
            .grammar_rule_applications_containing_span(span)
            .into_iter()
            .find(|application| application.rule_name == rule_name)
            .expect("span should be contained by requested rule");
        let effective = artifacts
            .grammar_parse
            .effective_rules
            .iter()
            .find(|rule| rule.id == application.rule)
            .expect("application should reference an effective grammar rule");
        let rule = artifacts
            .grammar_parse
            .rules
            .iter()
            .find(|rule| rule.id == effective.selected_rule)
            .expect("effective rule should reference a direct grammar rule");
        crate::source_data::dump(&rule.expression_data)
    };

    let parameter_start = source.find("x, y").expect("parameter list");
    let parameter_data = rule_data_for_span(
        Span::new(parameter_start, parameter_start + "x, y".len()),
        "parameter-list",
    );
    assert!(parameter_data.contains("element-text: \"parameter\""));
    assert!(parameter_data.contains("trailing-separator: #t"));

    let vector_start = source.find("#[1, 2]").expect("vector literal");
    let vector_data = rule_data_for_span(
        Span::new(vector_start, vector_start + "#[1, 2]".len()),
        "vector-expression",
    );
    assert!(vector_data.contains("element-text: \"expression\""));
    assert!(vector_data.contains("allows-empty: #t"));

    let argument_start = source.rfind("x, y").expect("argument list");
    let argument_data = rule_data_for_span(
        Span::new(argument_start, argument_start + "x, y".len()),
        "argument-list",
    );
    assert!(argument_data.contains("element-text: \"argument\""));
    assert!(argument_data.contains("minimum-count: 1"));
}

#[test]
fn parse_view_reports_grammar_diagnostics_for_source_span() {
    let source = "define classs foo (<object>) end;";
    let artifacts =
        CompilerSession::compile_source("bad-keyword.loko", source, RuntimeMode::CompileOnly);
    let unexpected_span = Span::new(7, 13);

    let view = artifacts.parse_view_for_span(unexpected_span);
    assert_eq!(view.span, unexpected_span);
    assert_eq!(view.diagnostics.len(), 1);
    assert_eq!(
        view.diagnostics[0].code,
        DiagnosticCode::SyntaxExpectedToken
    );
    assert_eq!(view.diagnostics[0].span, unexpected_span);
}

#[test]
fn parse_trace_renders_grammar_diagnostic_context() {
    let artifacts = CompilerSession::compile_source(
        "bad-syntax.loko",
        "define function main(",
        RuntimeMode::CompileOnly,
    );

    let trace = artifacts.dump_parse_trace();
    assert!(trace.contains("diagnostics:"));
    assert!(trace.contains("context=containing-rule-application"));
    assert!(trace.contains("application-span=0..21"));
    assert!(trace.contains("expected="));
}

#[test]
fn session_collects_stages_artifacts_and_runtime() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::RunMain);

    assert_eq!(artifacts.diagnostics, Vec::new());
    assert!(artifacts.lowered.is_some());
    assert!(artifacts.tape.is_some());
    assert!(matches!(
        artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(100)))
    ));
    assert!(
        artifacts
            .artifact_reports()
            .iter()
            .any(|report| matches!(report.artifact, QueryArtifact::TapeProgram))
    );
    assert!(artifacts.dump_stage(DumpStage::Syntax).contains("Function"));
    assert!(artifacts.dump_stage(DumpStage::Ast).contains("function"));
    assert!(
        artifacts
            .dump_stage(DumpStage::Ast)
            .contains("radius :: <integer>")
    );
    assert!(artifacts.dump_stage(DumpStage::Sem).contains("slot s0"));
    assert!(
        artifacts
            .dump_stage(DumpStage::Sem)
            .contains(":: <integer>")
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Sem)
            .contains("generic-call")
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Sem)
            .contains("class-object")
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Sem)
            .contains("accessor-call")
    );
    let mop = artifacts.dump_stage(DumpStage::Mop);
    assert!(mop.contains("mop"));
    assert!(mop.contains("language environments:"));
    assert!(mop.contains("BaseLokoEnvironment"));
    assert!(mop.contains("grammars:"));
    assert!(mop.contains("BaseLokoGrammar"));
    assert!(mop.contains("grammar rules:"));
    assert!(mop.contains("function-definition"));
    assert!(mop.contains("grammar activations:"));
    assert!(mop.contains("classes:"));
    assert!(mop.contains("origin=native"));
    assert!(mop.contains("runtime=native"));
    assert!(mop.contains("initialization-plan:"));
    assert!(mop.contains("initialize-methods=deferred"));
    assert!(mop.contains("dispatch table:"));
    let eop = artifacts.dump_stage(DumpStage::Eop);
    assert!(eop.contains("eop"));
    assert!(eop.contains("object source:"));
    assert!(eop.contains("kind=source-file"));
    assert!(eop.contains("object language-environment:base-loko"));
    assert!(eop.contains("object grammar:base-loko"));
    assert!(eop.contains("object grammar-rule:base-loko/function-definition"));
    assert!(eop.contains("object effective-grammar-rule:base-loko/function-definition"));
    assert!(eop.contains("object grammar-activation:base-loko/source-file"));
    assert!(eop.contains("object class:c0"));
    assert!(eop.contains("object generic:g0"));
    assert!(eop.contains("object method:m0"));
    assert!(eop.contains("object function:f0"));
    assert!(eop.contains("object artifact:"));
    assert!(
        artifacts
            .dump_stage(DumpStage::Lowered)
            .contains("area#dispatch")
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Lowered)
            .contains("slot.read")
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Tape)
            .contains("program=\"interloko\"")
    );
    assert!(artifacts.dump_artifact_graph().contains("dependencies:"));
    assert!(
        artifacts
            .dump_artifact_graph()
            .contains("grammar-parse <- grammar-stack")
    );
    assert!(artifacts.dump_grammar_stack().contains("BaseLokoGrammar"));
    let parse_trace = artifacts.dump_parse_trace();
    assert!(parse_trace.contains("rule provenance:"));
    assert!(parse_trace.contains("rule applications:"));
    assert!(parse_trace.contains("rule-name=function-definition"));
    let shadow = artifacts.dump_parser_shadow_report();
    assert!(shadow.contains("parser shadow status=oracle-unavailable"));
    assert!(shadow.contains("implementation source-authored-base-loko-grammar"));
    assert!(shadow.contains("top-level-signature class-definition,generic-definition,method-definition,function-definition"));
    assert!(
        artifacts
            .explain_grammar_rule("grammar-rule:base-loko/function-definition")
            .is_some()
    );
    let expression = artifacts
        .explain_grammar_expression("grammar-rule:base-loko/function-definition")
        .expect("grammar rule expression");
    assert!(expression.contains("grammar expression grammar-rule:base-loko/function-definition"));
    assert!(expression.contains("rule function-definition"));
    assert!(expression.contains("data sequence("));
    assert!(
        artifacts
            .explain_grammar_environment("language-environment:base-loko")
            .expect("language environment grammar list")
            .contains("grammar:base-loko")
    );
    assert!(
        artifacts
            .explain_direct_grammar_rules("grammar:base-loko")
            .expect("direct rule list")
            .contains("grammar-rule:base-loko/function-definition")
    );
    assert!(
        artifacts
            .explain_effective_grammar_rules("grammar:base-loko")
            .expect("effective rule list")
            .contains("effective-grammar-rule:base-loko/function-definition")
    );
    assert!(
        artifacts
            .explain_grammar_activations("grammar:base-loko")
            .expect("activation list")
            .contains("grammar-activation:base-loko/source-file")
    );
}

#[test]
fn session_reports_artifact_work_and_timing_fields() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::RunMain);
    let metrics = artifacts.artifact_metrics();

    let parse = metrics
        .iter()
        .find(|report| report.artifact == QueryArtifact::Parse)
        .expect("parse metric should be present");
    assert!(parse.metrics.work_units > 0);
    assert_eq!(parse.metrics.elapsed_ticks, 1);

    let runtime = metrics
        .iter()
        .find(|report| report.artifact == QueryArtifact::RuntimeResult)
        .expect("runtime metric should be present");
    assert_eq!(runtime.metrics.work_units, 1);

    let graph = artifacts.dump_artifact_graph();
    assert!(graph.contains("work="));
    assert!(graph.contains("ticks="));
    assert!(graph.contains("ns="));
}

#[test]
fn session_captures_execution_trace_when_requested() {
    let artifacts = CompilerSession::compile_source(
        "area.loko",
        AREA,
        RuntimeMode::RunMainTraced {
            detail: ExecutionTraceDetail::Boundaries,
        },
    );
    assert!(matches!(
        artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(100)))
    ));
    let trace = artifacts
        .runtime_trace
        .as_ref()
        .expect("trace should be captured");
    assert_eq!(trace.detail(), ExecutionTraceDetail::Boundaries);
    assert_eq!(trace.recording().status(), Ok(()));
    assert!(trace.recording().instruction_status().is_none());
    trace
        .recording()
        .replay()
        .expect("a complete recording replays without the live host");

    let view = artifacts.execution_trace_view(trace);
    assert!(view.is_resolved());
    let entry = view.entry().expect("entry should be captured");
    assert_eq!(entry.name(), Some("main"));
    assert_eq!(
        entry.object_id(),
        Some(EnvironmentObjectId::new("function:f0"))
    );
    // main and the method: the runtime selects the method directly.
    assert!(view.activation_count() >= 2);
    let make = view
        .host_calls()
        .find(|call| call.symbol == Some("interloko.make_object"))
        .expect("main makes the circle through the host");
    assert_eq!(make.location.function.name(), Some("main"));
    assert!(make.stack.depth() >= Some(1));
    // The method reads its slot on the tape, an object query rather than a host call.
    assert!(
        view.host_calls()
            .all(|call| call.symbol != Some("interloko.slot_get"))
    );
    let slot_read = trace
        .recording()
        .object_queries()
        .iter()
        .find(|query| matches!(query.answer, recording::ObjectAnswer::Field { .. }))
        .expect("the method reads a slot field");
    let location = view.location(slot_read.location);
    assert!(matches!(
        location.function.kind(),
        Some(lower::FunctionKind::Method(_))
    ));
    let source = location.source.expect("slot read has a span");
    assert_eq!(&AREA[source.offset..source.offset + 1], "c");
    let outcome = view.outcome().expect("outcome should be captured");
    assert!(matches!(
        outcome.result,
        recording::Outcome::Returned([recording::RecordedValue::I64(100)])
    ));

    let dump = artifacts.dump_execution_trace();
    assert!(dump.starts_with("execution trace: boundaries\n  capture: complete\n"));
    assert!(dump.contains("invocation: main [function:f0] args=()"));
    assert!(dump.contains("host-call interloko.make_object"));
    assert!(dump.contains("object queries: 2"));
    assert!(dump.contains("obj.field obj#"));
    assert!(dump.contains("outcome: returned (100) at main@"));
    assert!(!dump.contains("instructions:"));

    let plain = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::RunMain);
    assert!(plain.runtime_trace.is_none());
    assert!(
        plain
            .dump_execution_trace()
            .contains("traced execution was not requested")
    );
}

#[test]
fn slots_identity_constants_and_literals_need_no_host_call_once_read() {
    let source = "\
define class <cell> (<object>)
  slot n :: <integer>, required-init-keyword: n:;
  slot next, init-value: #f;
end;
define constant $nil :: <cell> = make(<cell>, n: 0);
define function label() => <string> \"cell\" end;
define function main() => <integer>
  let c = make(<cell>, n: 1);
  let total = 0;
  for (i from 0 below 10)
    c.n := c.n + $nil.n + 1;
    c.next := $nil;
    if (c.next == $nil) total := total + 1 end;
    if (label() == label()) total := total + 1 end
  end;
  total + c.n
end;";
    let artifacts = CompilerSession::compile_source(
        "cells.loko",
        source,
        RuntimeMode::RunMainTraced {
            detail: ExecutionTraceDetail::Boundaries,
        },
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let dump = artifacts.dump_execution_trace();
    assert!(dump.contains("outcome: returned (31)"), "{dump}");
    // Slots are read and stored on the tape, `==` with a `<cell>` compares handles, and
    // the constant's value and the literal's string are each asked for once, then kept
    // in a global.
    for symbol in ["slot_get", "slot_set", "identical"] {
        assert!(
            !dump.contains(&format!("host-call interloko.{symbol} ")),
            "{symbol}: {dump}"
        );
    }
    assert_eq!(
        dump.matches("host-call interloko.constant.read ").count(),
        1
    );
    assert_eq!(
        dump.matches("host-call interloko.literal.string ").count(),
        1
    );
    assert!(dump.contains("obj.set_field obj#"));
}

#[test]
fn casts_and_makes_of_named_classes_need_no_host_call_until_a_cast_fails() {
    let source = "\
define class <shape> (<object>) end;
define class <circle> (<shape>)
  slot radius :: <integer>, required-init-keyword: radius:;
end;
define class <square> (<shape>) end;
define function radius-of(s :: <object>) => <integer>
  as(<circle>, s).radius
end;
define function main() => <integer>
  let fine = radius-of(make(<circle>, radius: 5));
  let failed = block () radius-of(make(<square>)) exception (e :: <type-error>) 100 end;
  let scalar = block () radius-of(7) exception (e :: <type-error>) 1000 end;
  fine + failed + scalar
end;";
    let artifacts = CompilerSession::compile_source(
        "cast.loko",
        source,
        RuntimeMode::RunMainTraced {
            detail: ExecutionTraceDetail::Boundaries,
        },
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let dump = artifacts.dump_execution_trace();
    assert!(dump.contains("outcome: returned (1105)"), "{dump}");
    // The circle's cast reads its class key on the tape; the square
    // and the boxed integer ask the host, which signals.
    assert_eq!(dump.matches("host-call interloko.cast_object").count(), 2);
    assert_eq!(dump.matches("threw interloko.check_failed").count(), 2);
    // `make` of a class literal reads no class metaobject.
    assert!(!dump.contains("interloko.meta.class_object"));
}

#[test]
fn traced_nested_calls_keep_exact_callers_and_outcome_stacks() {
    for should_trap in [false, true] {
        let expression = if should_trap { "helper(x)" } else { "x + 1" };
        let source = format!(
            "define function helper(x :: <integer>) => <integer>\n  {expression}\nend;\ndefine function main()\n  helper(41)\nend;"
        );
        // Little fuel ends the runaway recursion in a trap, with its
        // instructions within the trace's limit. (Running out of stack
        // signals a condition instead.)
        let mut session = CompilerSession::new();
        session.set_run_limits(RunLimits {
            fuel: 2_000,
            ..RunLimits::DEFAULT
        });
        let id = session.add_source("nested.loko", &source);
        let artifacts = session
            .compile(
                id,
                RuntimeMode::RunMainTraced {
                    detail: ExecutionTraceDetail::Instructions,
                },
            )
            .expect("the source was added");
        assert!(
            artifacts.diagnostics.is_empty(),
            "{:?}",
            artifacts.diagnostics
        );
        if should_trap {
            assert!(matches!(
                artifacts.runtime_result,
                Some(RuntimeResult::Trap { .. })
            ));
        } else {
            assert!(matches!(
                artifacts.runtime_result,
                Some(RuntimeResult::Returned(FunctionValue::Integer(42)))
            ));
        }
        let trace = artifacts.runtime_trace.as_ref().unwrap();
        let view = artifacts.execution_trace_view(trace);
        let tape = &artifacts.tape.as_ref().unwrap().program();
        let is_call_site = |location: TracedLocation<'_>| {
            execution_tape::disasm::disassemble_function(
                tape.program(),
                location.function.id().func,
            )
            .unwrap()
            .instruction(location.pc)
            .unwrap()
            .opcode()
            .is_call_like()
        };
        assert_eq!(
            trace.recording().instruction_status(),
            Some(recording::InstructionStatus::Complete)
        );

        let mut nested = 0;
        for step in view.instructions() {
            let depth = step.stack.depth().expect("call frames are recorded");
            let callers: Vec<_> = step.stack.locations().skip(1).collect();
            assert_eq!(callers.len(), depth - 1);
            for caller in callers {
                assert!(is_call_site(caller));
                nested += 1;
            }
            if depth > 1 {
                assert_eq!(step.location.function.name(), Some("helper"));
            }
        }
        assert!(nested > 0);

        let outcome = view.outcome().expect("outcome should be captured");
        let stack: Vec<_> = outcome.stack.locations().collect();
        if should_trap {
            let recording::Outcome::Trapped(trap) = outcome.result else {
                panic!("expected a trap, found {:?}", outcome.result);
            };
            assert!(matches!(trap.trap, execution_tape::vm::Trap::FuelExceeded));
            // The trap stack is pinned before unwinding: every activation
            // is still present, each suspended at its call instruction.
            assert_eq!(stack.len(), view.activation_count());
            assert!(stack.iter().skip(1).all(|caller| is_call_site(*caller)));
            assert_eq!(stack.last().unwrap().function.name(), Some("main"));
        } else {
            assert!(matches!(
                outcome.result,
                recording::Outcome::Returned([recording::RecordedValue::I64(42)])
            ));
            assert_eq!(view.activation_count(), 2);
            assert_eq!(stack.len(), 1);
        }
        let dump = artifacts.dump_execution_trace();
        assert!(dump.contains(" call -> helper@0 "));
        assert!(dump.contains(" instr helper@0 (2:") && dump.contains(") depth=2 "));
        assert!(dump.contains(if should_trap {
            "outcome: trapped: fuel limit exceeded at helper@"
        } else {
            "outcome: returned (42) at main@"
        }));
    }
}

#[test]
fn session_can_capture_instruction_trace_for_named_runs() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);
    let traced = artifacts
        .call_function("main", &[], Some(ExecutionTraceDetail::Instructions))
        .expect("main should run");
    assert_eq!(traced.value, FunctionValue::Integer(100));
    let trace = traced.trace.expect("trace should be captured");
    let view = artifacts.execution_trace_view(&trace);
    assert!(view.instructions().len() > 0);
    // Typing proves `area`'s argument class, so the send calls the
    // method through its link.
    assert!(
        view.instructions()
            .any(|step| step.mnemonic() == "call.link" && step.next.is_some())
    );
    assert!(
        artifacts
            .execution_trace_view(&trace)
            .render()
            .contains(" instr main@0 ")
    );
}

#[test]
fn grammar_object_ids_survive_harmless_source_edits() {
    let source_file = SourceFileId::from_path("examples/area.loko");
    let before = CompilerSession::compile_source_with_id(
        source_file,
        "examples/area.loko",
        AREA,
        RuntimeMode::CompileOnly,
    );
    let after = CompilerSession::compile_source_with_id(
        source_file,
        "examples/area.loko",
        &AREA.replace(
            "define generic area(x);",
            "define generic area(x); // harmless",
        ),
        RuntimeMode::CompileOnly,
    );

    let before_objects = before.environment_objects();
    let after_objects = after.environment_objects();
    for id in [
        "language-environment:base-loko",
        "grammar:base-loko",
        "grammar-rule:base-loko/function-definition",
        "grammar-activation:base-loko/source-file",
    ] {
        assert_eq!(
            eop_object(&before_objects, id).id,
            eop_object(&after_objects, id).id
        );
    }
}

const SHAPES_WITH_UNTAKEN_REFUTED_CALL: &str = "define class <shape> (<object>)\nend;\n\
        define class <circle> (<shape>)\nend;\n\
        define generic area(x);\n\
        define method area(c :: <circle>)\n  7\nend;\n\
        define function measure(s :: <shape>)\n  area(s)\nend;\n\
        define function main()\n  \
        if (1 < 2) area(make(<circle>)) else area(make(<shape>)) end\nend;";

#[test]
fn soft_typing_warnings_ride_the_diagnostic_list_without_blocking() {
    let artifacts = CompilerSession::compile_source(
        "typing.loko",
        SHAPES_WITH_UNTAKEN_REFUTED_CALL,
        RuntimeMode::RunMain,
    );

    assert_eq!(artifacts.diagnostics.len(), 1);
    let warning = &artifacts.diagnostics[0];
    assert_eq!(
        warning.code,
        DiagnosticCode::TypingDispatchNoApplicableMethod
    );
    assert_eq!(warning.severity, crate::diagnostic::Severity::Warning);
    assert_eq!(artifacts.typing.diagnostics, artifacts.diagnostics);
    assert!(!artifacts.has_errors());
    assert!(artifacts.tape.is_some());
    assert!(matches!(
        artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(7)))
    ));
    assert!(
        artifacts
            .dump_stage(DumpStage::Typing)
            .contains("s1 dispatch refuted rule=dispatch-no-applicable-method")
    );
}

#[test]
fn error_severity_typing_findings_block_running_strict_or_not() {
    // A policy that reports the refuted send at `error` blocks running
    // as the strict preset's errors do: every typing error does, though
    // the code it reports on was lowered.
    for (spec, error_count) in [("dispatch.refuted=error", 1), ("strict", 2)] {
        let config = typing::TypingConfig::soft()
            .apply_spec(spec)
            .expect("valid policy");
        let mut session = IncrementalCompilerSession::new();
        let id = session.add_source("typing.loko", SHAPES_WITH_UNTAKEN_REFUTED_CALL);
        let soft = session
            .compile(id, RuntimeMode::RunMain)
            .expect("source was just added")
            .artifacts;
        assert!(matches!(
            soft.runtime_result,
            Some(RuntimeResult::Returned(FunctionValue::Integer(7)))
        ));
        let mut runtime = soft.runtime().expect("soft code runs");

        session.set_typing_config(config);
        let blocked = session
            .compile(id, RuntimeMode::RunMain)
            .expect("source was just added")
            .artifacts;
        assert!(blocked.tape.is_some(), "{spec}");
        assert!(blocked.runtime_result.is_none(), "{spec}");
        let Err(FunctionCallError::CompilationFailed { errors }) = blocked.check_runnable() else {
            panic!("{spec}: typing errors should block running");
        };
        assert_eq!(errors.len(), error_count, "{spec}");
        for (index, error) in &errors {
            assert_eq!(&blocked.diagnostics[*index], error, "{spec}");
        }
        let report = blocked.check_runnable().unwrap_err().to_string();
        assert!(
            report.starts_with(&format!(
                "compilation reported {error_count} error{}: diagnostic:d0 typing.",
                if error_count == 1 { "" } else { "s" }
            )),
            "{report}"
        );
        assert!(report.contains("(typing:def"), "{report}");

        // Every way to run or install the code is refused the same way,
        // including a runtime image made for the code before the change.
        assert!(matches!(
            blocked.call_function("main", &[], None),
            Err(FunctionCallError::CompilationFailed { .. })
        ));
        assert!(matches!(
            blocked.runtime(),
            Err(FunctionCallError::CompilationFailed { .. })
        ));
        assert!(matches!(
            blocked.code_unit(),
            Err(FunctionCallError::CompilationFailed { .. })
        ));
        assert!(matches!(
            runtime.call_function(&blocked, "main", &[], None),
            Err(FunctionCallError::CompilationFailed { .. })
        ));
        let traced = session
            .compile(
                id,
                RuntimeMode::RunMainTraced {
                    detail: ExecutionTraceDetail::Boundaries,
                },
            )
            .expect("source was just added")
            .artifacts;
        assert!(traced.runtime_result.is_none());
        assert!(
            traced
                .dump_execution_trace()
                .starts_with("execution trace unavailable: main did not run: compilation reported"),
            "{spec}"
        );

        // Back under soft typing the same source runs again.
        session.set_typing_config(typing::TypingConfig::soft());
        let again = session
            .compile(id, RuntimeMode::RunMain)
            .expect("source was just added")
            .artifacts;
        assert!(matches!(
            again.runtime_result,
            Some(RuntimeResult::Returned(FunctionValue::Integer(7)))
        ));
    }

    // A fresh compile blocks the same way.
    let mut session = CompilerSession::new();
    session.set_typing_config(typing::TypingConfig::strict());
    let id = session.add_source("typing.loko", SHAPES_WITH_UNTAKEN_REFUTED_CALL);
    let artifacts = session
        .compile(id, RuntimeMode::RunMain)
        .expect("source was just added");
    assert!(artifacts.tape.is_some());
    assert!(artifacts.runtime_result.is_none());
}

#[test]
fn session_typing_config_sets_reporting_policy() {
    let mut session = CompilerSession::new();
    assert_eq!(session.typing_config(), typing::TypingConfig::soft());
    session.set_typing_config(typing::TypingConfig::strict());
    let id = session.add_source("typing.loko", SHAPES_WITH_UNTAKEN_REFUTED_CALL);
    let artifacts = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");

    let codes = artifacts
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.code, diagnostic.severity))
        .collect::<Vec<_>>();
    // The strict preset holds every definition to strict typing: the
    // runtime-checked send is unproved, and the refuted one an error.
    assert_eq!(
        codes,
        [
            (
                DiagnosticCode::TypingUnprovedDispatch,
                crate::diagnostic::Severity::Error
            ),
            (
                DiagnosticCode::TypingDispatchNoApplicableMethod,
                crate::diagnostic::Severity::Error
            ),
        ]
    );
    assert!(artifacts.has_errors());
    // Typing errors do not stop lowering, only running.
    assert!(artifacts.tape.is_some());
}

#[test]
fn typing_config_change_rederives_diagnostics_without_recompiling() {
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("typing.loko", SHAPES_WITH_UNTAKEN_REFUTED_CALL);
    let soft = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    session.set_typing_config(typing::TypingConfig::silent());
    let silent = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");

    assert_eq!(soft.artifacts.diagnostics.len(), 1);
    assert!(silent.artifacts.diagnostics.is_empty());
    assert_eq!(
        silent.artifacts.typing.config,
        typing::TypingConfig::silent()
    );
    assert_eq!(
        silent.artifacts.typing.definitions,
        soft.artifacts.typing.definitions
    );

    let main = silent.artifacts.sem.functions[1].definition;
    for reused in [
        QueryArtifact::Bind,
        QueryArtifact::DefinitionTyping(main),
        QueryArtifact::LoweredModule,
        QueryArtifact::TapeProgram,
    ] {
        assert_eq!(
            cache_action(&silent, reused),
            Some(CacheAction::Reused),
            "{reused:?}"
        );
    }
    for recomputed in [
        QueryArtifact::TypingConfig,
        QueryArtifact::Typing,
        QueryArtifact::Diagnostics,
    ] {
        assert_eq!(
            cache_action(&silent, recomputed),
            Some(CacheAction::Recomputed),
            "{recomputed:?}"
        );
    }
    let config_report =
        cache_report(&silent, QueryArtifact::TypingConfig).expect("typing config report");
    assert!(config_report.invalidated);
    assert!(config_report.affected);
}

#[test]
fn toggling_strictness_re_reports_typing_without_retyping_or_lowering() {
    // `strict` is padded out in the plain version so spans do not move
    // and every reuse below is about strictness alone.
    let plain = "define class <shape> (<object>)\nend;\n\
            define class <circle> (<shape>)\nend;\n\
            define generic area(x);\n\
            define method area(c :: <circle>)\n  7\nend;\n\
            define        function measure(s :: <shape>)\n  area(s)\nend;\n\
            define function main()\n  measure(make(<circle>))\nend;";
    let strict = plain.replace("define        function", "define strict function");
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("strict.loko", plain);
    let before = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    assert!(before.artifacts.diagnostics.is_empty());

    let update = session
        .edit_and_compile(id, &strict, RuntimeMode::CompileOnly)
        .expect("source exists");
    assert_eq!(
        update
            .artifacts
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>(),
        [DiagnosticCode::TypingUnprovedDispatch]
    );
    let measure = update.artifacts.sem.functions[0].definition;
    let main = update.artifacts.sem.functions[1].definition;
    let affected = update
        .diff
        .as_ref()
        .expect("an edit has a diff")
        .affected
        .iter()
        .map(|report| report.artifact)
        .collect::<Vec<_>>();
    assert_eq!(
        affected,
        [
            QueryArtifact::Strictness(measure),
            QueryArtifact::Typing,
            QueryArtifact::Diagnostics,
        ]
    );
    for reused in [
        QueryArtifact::DefinitionSem(measure),
        QueryArtifact::DefinitionTyping(measure),
        QueryArtifact::DefinitionTyping(main),
        QueryArtifact::LoweredModule,
        QueryArtifact::TapeProgram,
    ] {
        assert_eq!(
            cache_action(&update, reused),
            Some(CacheAction::Reused),
            "{reused:?}"
        );
    }
    for recomputed in [
        QueryArtifact::Strictness(measure),
        QueryArtifact::Typing,
        QueryArtifact::Diagnostics,
    ] {
        assert_eq!(
            cache_action(&update, recomputed),
            Some(CacheAction::Recomputed),
            "{recomputed:?}"
        );
    }

    // The session-wide policy reaches the same diagnostics through the
    // typing configuration.
    session.set_typing_config(typing::TypingConfig::strict());
    let edited = session
        .edit_and_compile(id, plain, RuntimeMode::CompileOnly)
        .expect("source exists");
    assert_eq!(edited.artifacts.diagnostics.len(), 1);
    assert_eq!(
        edited.artifacts.typing.strictness(measure),
        Some(typing::StrictSource::Policy)
    );
    session.set_typing_config(typing::TypingConfig::soft());
    let soft = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source exists");
    assert!(soft.artifacts.diagnostics.is_empty());
    for reused in [
        QueryArtifact::Strictness(measure),
        QueryArtifact::DefinitionTyping(measure),
        QueryArtifact::LoweredModule,
        QueryArtifact::TapeProgram,
    ] {
        assert_eq!(
            cache_action(&soft, reused),
            Some(CacheAction::Reused),
            "{reused:?}"
        );
    }
    assert_eq!(
        cache_action(&soft, QueryArtifact::Diagnostics),
        Some(CacheAction::Recomputed)
    );
}

#[test]
fn editing_one_definition_keeps_other_definition_typing_reused() {
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("typing.loko", SHAPES_WITH_UNTAKEN_REFUTED_CALL);
    let _ = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    let edited = SHAPES_WITH_UNTAKEN_REFUTED_CALL.replace(
        "else area(make(<shape>)) end",
        "else area(make(<circle>)) end",
    );
    let update = session
        .edit_and_compile(id, &edited, RuntimeMode::CompileOnly)
        .expect("source exists");

    let measure = update.artifacts.sem.functions[0].definition;
    let main = update.artifacts.sem.functions[1].definition;
    assert!(update.artifacts.diagnostics.is_empty());
    assert_eq!(
        cache_action(&update, QueryArtifact::DefinitionTyping(measure)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::DefinitionTyping(main)),
        Some(CacheAction::Recomputed)
    );

    // Shifting every span leaves per-definition typing reusable.
    let shifted = session
        .edit_and_compile(id, &format!("\n\n{edited}"), RuntimeMode::CompileOnly)
        .expect("source exists");
    assert_eq!(
        cache_action(&shifted, QueryArtifact::DefinitionTyping(main)),
        Some(CacheAction::Reused)
    );
}

/// Asserts that every dispatch record reads its argument classes from
/// the typing decision at the same owner and site.
fn assert_dispatch_records_agree_with_typing(artifacts: &SessionArtifacts) {
    for record in artifacts.dispatch_sites() {
        let decision = artifacts
            .typing
            .decision(record.owner.definition, record.site)
            .expect("every dispatch record has a typing decision");
        assert_eq!(decision.check, typing::TypingCheck::Dispatch);
        assert_eq!(decision.span, record.span);
        let exact = decision
            .actual
            .iter()
            .map(|ty| ty.exact_class(&artifacts.sem))
            .collect::<Vec<_>>();
        assert_eq!(record.exact_static_classes, exact, "{}", record.id);
        if exact.iter().all(Option::is_some) {
            assert_eq!(
                record.selected_method, decision.selected_method,
                "{}",
                record.id
            );
        }
    }
}

#[test]
fn dispatch_records_take_argument_classes_from_typing_decisions() {
    let artifacts = CompilerSession::compile_source(
        "dispatch.loko",
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define generic area(x);\n\
             define method area(s :: <shape>)\n  1\nend;\n\
             define method area(c :: <circle>)\n  7\nend;\n\
             define function main() => <integer>\n  \
             let maker :: callable() => <shape> = method () => <shape> make(<circle>) end;\n  \
             let s :: <shape> = make(<circle>);\n  \
             area(maker()) + area(s)\nend;",
        RuntimeMode::RunMain,
    );
    assert!(
        artifacts.diagnostics.is_empty(),
        "{:?}",
        artifacts.diagnostics
    );
    assert!(matches!(
        artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(14)))
    ));
    let records = artifacts.dispatch_sites();
    let [called, local] = records.as_slice() else {
        panic!("two dispatch records: {records:?}");
    };
    // A callable declared to return <shape> may return any subclass, so
    // its result has no exact class and dispatch stays at run time.
    assert_eq!(called.exact_static_classes, [None]);
    assert!(called.runtime_needed);
    assert_eq!(called.selected_method, None);
    // A local bound to a `make` has that exact class, as flow typing
    // knows, even though its declared type is wider.
    let circle = artifacts
        .sem
        .classes
        .iter()
        .find(|class| class.name == "<circle>")
        .expect("<circle>")
        .id;
    assert_eq!(local.exact_static_classes, [Some(circle)]);
    assert_eq!(local.selected_method, Some(artifacts.sem.methods[1].id));
    assert_dispatch_records_agree_with_typing(&artifacts);
    assert_dispatch_records_agree_with_typing(&CompilerSession::compile_source(
        "typing.loko",
        SHAPES_WITH_UNTAKEN_REFUTED_CALL,
        RuntimeMode::CompileOnly,
    ));
}

#[test]
fn typing_config_and_decisions_project_as_typed_eop_objects() {
    let artifacts = CompilerSession::compile_source(
        "typing.loko",
        SHAPES_WITH_UNTAKEN_REFUTED_CALL,
        RuntimeMode::CompileOnly,
    );
    let objects = artifacts.environment_objects();

    let config = eop_object(&objects, "typing-config:session");
    assert_eq!(config.kind, EnvironmentKind::TypingConfig);
    assert!(
        config
            .affordances
            .contains(EnvironmentAffordance::ShowTyping)
    );
    assert_eq!(
        config.typing,
        Some(TypingFacet::Config {
            config: typing::TypingConfig::soft(),
            status: typing::TypingStatus::Checked,
        })
    );

    let decisions = objects
        .iter()
        .filter(|object| object.kind == EnvironmentKind::TypingDecision)
        .collect::<Vec<_>>();
    assert_eq!(decisions.len(), artifacts.typing.decisions().count());
    let refuted = decisions
        .iter()
        .find_map(|object| match &object.typing {
            Some(TypingFacet::Decision {
                decision, severity, ..
            }) if decision.verdict == typing::TypingVerdict::Refuted => {
                Some((*object, decision, *severity))
            }
            _ => None,
        })
        .expect("refuted decision object");
    let (object, decision, severity) = refuted;
    let main = artifacts.sem.functions[1].definition;
    assert_eq!(decision.owner, main);
    assert_eq!(severity, typing::TypingSeverity::Warning);
    assert_eq!(object.source.definition, Some(main));
    assert_eq!(object.source.span, Some(decision.span));
    assert!(
        object
            .artifacts
            .keys
            .contains(&QueryArtifact::DefinitionTyping(main).key(artifacts.source.id))
    );

    let explanation = artifacts
        .explain_typing(object.id.as_str())
        .expect("decision explanation");
    assert!(explanation.contains("rule: dispatch-no-applicable-method"));
    assert!(explanation.contains("actual: exactly <shape>"));
    assert_eq!(
        artifacts.explain_typing("typing-config:session"),
        Some(artifacts.dump_stage(DumpStage::Typing))
    );
    let main_object = objects
        .iter()
        .find(|object| {
            object.kind == EnvironmentKind::Function && object.source.definition == Some(main)
        })
        .expect("main function object");
    assert!(
        artifacts
            .explain_typing(main_object.id.as_str())
            .expect("definition typing")
            .contains("function main")
    );
    assert_eq!(artifacts.explain_typing("typing:missing"), None);
}

#[test]
fn decisions_name_their_dependencies_and_contracts_list_dependents() {
    let artifacts = CompilerSession::compile_source(
        "contracts.loko",
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  7\nend;\n\
             define function pick() => <shape>\n  make(<circle>)\nend;\n\
             define function main()\n  area(pick())\nend;",
        RuntimeMode::CompileOnly,
    );
    let objects = artifacts.environment_objects();
    let pick = artifacts.sem.functions[0].definition;
    let main = artifacts.sem.functions[1].definition;
    let decision = objects
        .iter()
        .find(|object| object.kind == EnvironmentKind::TypingDecision)
        .expect("one typing decision");
    let Some(TypingFacet::Decision {
        reasons,
        depends_on,
        codegen,
        ..
    }) = &decision.typing
    else {
        panic!("decision facet: {:?}", decision.typing);
    };
    assert_eq!(*codegen, CheckCodegen::Guarded);
    assert_eq!(reasons.len(), 1);
    assert!(reasons[0].starts_with("contract(declared)@"), "{reasons:?}");
    assert_eq!(
        depends_on,
        &[
            typing::TypingDependency::Contract(pick),
            typing::TypingDependency::Methods(artifacts.sem.generics[0].id),
        ]
    );
    let contract_id = format!("contract:{pick}");
    assert!(
        decision.inspection.detail.contains(&format!(
            "depends-on={contract_id},generic:g0 codegen=guarded"
        )),
        "{}",
        decision.inspection.detail
    );
    let explanation = artifacts
        .explain_typing(decision.id.as_str())
        .expect("decision explanation");
    assert!(explanation.contains(&format!("depends-on: {contract_id}\n")));
    // A checked dispatch sends through a guard under the default policy
    // too: observed, not proved.
    assert!(explanation.contains("codegen: guarded (policy proved)\n"));

    let contract = eop_object(&objects, &contract_id);
    assert_eq!(contract.kind, EnvironmentKind::Contract);
    assert_eq!(contract.source.definition, Some(pick));
    assert!(
        contract
            .affordances
            .contains(EnvironmentAffordance::ShowDependents)
    );
    assert_eq!(
        contract.typing,
        Some(TypingFacet::Contract {
            definition: pick,
            contract: artifacts.sem.contract(pick).expect("pick has a contract"),
        })
    );
    assert!(
        contract
            .inspection
            .detail
            .ends_with("params=() results=(<shape>) dependents=1")
    );
    let dependents = artifacts
        .explain_contract_dependents(&contract_id)
        .expect("dependents");
    assert!(dependents.contains("results: (<shape>)\n"), "{dependents}");
    assert!(dependents.contains("dependents: 1\n"), "{dependents}");
    assert!(
        dependents.contains(&format!("  {} dispatch", decision.id.as_str())),
        "{dependents}"
    );
    // Every function, generic, and method has a contract object; the
    // generic's own contract is not what the call's reason cites.
    let main_contract = artifacts
        .explain_contract_dependents(&format!("contract:{main}"))
        .expect("main's contract");
    assert!(main_contract.contains("dependents: 0\n"));
    let generic = artifacts.sem.generics[0].definition;
    assert!(
        objects
            .iter()
            .any(|object| object.id.as_str() == format!("contract:{generic}"))
    );
    assert_eq!(
        artifacts.explain_contract_dependents("contract:missing"),
        None
    );
}

#[test]
fn show_types_lists_a_definitions_binding_types() {
    let artifacts = CompilerSession::compile_source(
        "types.loko",
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define function main() => <integer>\n  \
             let s :: <shape> = make(<circle>);\n  \
             if (instance?(s, <circle>)) 1 else 0 end\nend;\n\
             define constant $one = 1;",
        RuntimeMode::CompileOnly,
    );
    assert!(artifacts.diagnostics.is_empty() || !artifacts.has_errors());
    let objects = artifacts.environment_objects();
    let main = eop_object(&objects, "function:f0");
    assert!(main.affordances.contains(EnvironmentAffordance::ShowTypes));
    let types = artifacts.explain_types("function:f0").expect("main types");
    assert!(types.contains("function main"), "{types}");
    assert!(
        types.contains("local s@") && types.contains("exactly <circle> declared=<shape>"),
        "{types}"
    );
    assert!(types.contains("    result "), "{types}");
    let constant = artifacts
        .explain_types("constant:k0")
        .expect("constant types");
    assert!(
        constant.contains("result singleton(1) because=literal@"),
        "{constant}"
    );
    assert_eq!(artifacts.explain_types("class:c1"), None);
    assert_eq!(
        artifacts.dump_environment_object_stage("function:f0", DumpStage::Types),
        Some(types)
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Types)
            .starts_with("types status=checked definitions=2 ")
    );
    let s = artifacts.sem.functions[0].locals[0].id;
    let report = artifacts
        .type_of(&typing::TypeSelector::Binding {
            definition: artifacts.sem.functions[0].definition,
            binding: typing::Binding::Local(s),
        })
        .expect("binding type");
    assert_eq!(
        typing::type_name(&artifacts.sem, &report.ty),
        "exactly <circle>"
    );
}

#[test]
fn grammar_environment_selection_changes_stack_and_cache_reports() {
    let source_file = SourceFileId::from_path("examples/grammar.loko");
    let mut session = IncrementalCompilerSession::new();
    session.add_source_with_id(source_file, "examples/grammar.loko", SIMPLE_MAIN);
    let base = session
        .compile(source_file, RuntimeMode::CompileOnly)
        .expect("source was just added");
    let derived = session
        .set_grammar_environment_and_compile(
            source_file,
            GrammarEnvironmentSelection::derived_host(),
            RuntimeMode::CompileOnly,
        )
        .expect("source was just added");

    assert!(
        base.artifacts
            .dump_grammar_stack()
            .contains("BaseLokoGrammar")
    );
    assert!(
        derived
            .artifacts
            .dump_grammar_stack()
            .contains("DerivedHostGrammar")
    );
    assert!(
        derived
            .artifacts
            .dump_stage(DumpStage::Eop)
            .contains("effective-grammar-rule:derived-host/function-definition")
    );

    let grammar_stack = derived
        .reports
        .iter()
        .find(|report| report.artifact == QueryArtifact::GrammarStack)
        .expect("grammar stack report");
    let grammar_parse = derived
        .reports
        .iter()
        .find(|report| report.artifact == QueryArtifact::GrammarParse)
        .expect("grammar parse report");
    let source = derived
        .reports
        .iter()
        .find(|report| report.artifact == QueryArtifact::Source)
        .expect("source report");

    assert_eq!(source.action, CacheAction::Reused);
    assert_eq!(grammar_stack.action, CacheAction::Recomputed);
    assert!(grammar_stack.invalidated);
    assert!(grammar_stack.affected);
    assert_eq!(grammar_parse.action, CacheAction::Recomputed);
    assert!(grammar_parse.invalidated);
    assert!(grammar_parse.affected);
}

#[test]
fn compiler_sessions_compile_through_their_owned_grammar_registry() {
    static EMPTY_ENVIRONMENTS: [&dyn grammar_frontend::GrammarEnvironmentProvider; 0] = [];
    static EMPTY_STAGED_ADAPTERS: [&dyn grammar_frontend::StagedGrammarAdapter; 0] = [];

    let registry = GrammarFrontendRegistry::new(&EMPTY_ENVIRONMENTS, &EMPTY_STAGED_ADAPTERS);
    let mut session = CompilerSession::with_grammar_registry(registry);
    let source = session.add_source("empty-registry.loko", SIMPLE_MAIN);
    let artifacts = session
        .compile(source, RuntimeMode::CompileOnly)
        .expect("source was just added");

    assert_eq!(session.grammar_registry(), registry);
    assert_eq!(artifacts.grammar_registry, registry);
    assert!(
        artifacts
            .grammar_parse
            .diagnostics
            .iter()
            .any(|diagnostic| {
                diagnostic
                    .args
                    .iter()
                    .any(|arg| arg.name == "environment" && arg.value.render() == "base-loko")
            })
    );

    let mut incremental = IncrementalCompilerSession::with_grammar_registry(registry);
    let source = incremental.add_source("empty-registry.loko", SIMPLE_MAIN);
    let update = incremental
        .compile(source, RuntimeMode::CompileOnly)
        .expect("source was just added");

    assert_eq!(incremental.grammar_registry(), registry);
    assert_eq!(update.artifacts.grammar_registry, registry);
    assert!(
        update
            .artifacts
            .grammar_parse
            .diagnostics
            .iter()
            .any(|diagnostic| {
                diagnostic
                    .args
                    .iter()
                    .any(|arg| arg.name == "environment" && arg.value.render() == "base-loko")
            })
    );
}

#[test]
fn session_runs_main_through_typed_scalar_results() {
    let run = |source: &str| {
        CompilerSession::compile_source("main.loko", source, RuntimeMode::RunMain)
            .runtime_result
            .expect("main should run")
    };

    assert!(matches!(
        run("define function main() => <boolean>\n  1 < 2\nend;"),
        RuntimeResult::Returned(FunctionValue::Boolean(true))
    ));
    let string = run("define function main() => <string>\n  \"glass\\nhouse\"\nend;");
    assert!(
        matches!(&string, RuntimeResult::Returned(FunctionValue::String(text)) if text == "glass\nhouse")
    );
    assert_eq!(string.to_string(), "returned \"glass\\nhouse\"");
    let object = run(
        "define class <box> (<object>)\n  slot value :: <integer>;\nend;\n\
             define function main()\n  make(<box>, value: 1)\nend;",
    );
    assert!(matches!(object, RuntimeResult::UnsupportedResult { .. }));
    assert_eq!(
        object.code(),
        Some(DiagnosticCode::RuntimeUnsupportedResult)
    );

    let mut registry = sem::HostMetaRegistry::new();
    registry.add_function(sem::HostFunction::new(
        "host-answer",
        Vec::new(),
        sem::HostValueKind::Integer,
    ));
    let artifacts = CompilerSession::compile_source_with_host_registry(
        "host.loko",
        "define function main()\n  host-answer()\nend;",
        RuntimeMode::RunMain,
        &registry,
    );
    let result = artifacts.runtime_result.expect("main should run");
    assert!(
        matches!(&result, RuntimeResult::HostFunctionFailed { name, .. } if name == "host-answer")
    );
    assert_eq!(
        result.code(),
        Some(DiagnosticCode::RuntimeHostFunctionFailed)
    );
}

#[test]
fn session_runs_named_zero_arg_functions() {
    let artifacts = CompilerSession::compile_source(
        "scratch.loko",
        "define function helper(x :: <integer>)\n  x + 1\nend;\n\
             define function __interloko_repl_expr_0()\n  helper(41)\nend;\n\
             define function object_result()\n  make(<box>, value: 1)\nend;\n\
             define class <box> (<object>)\n  slot value :: <integer>;\nend;",
        RuntimeMode::CompileOnly,
    );

    assert_eq!(artifacts.diagnostics, Vec::new());
    assert!(matches!(
        run_scalar(&artifacts, "__interloko_repl_expr_0"),
        Ok(FunctionValue::Integer(42))
    ));
    assert!(
        matches!(run_scalar(&artifacts, "missing"), Err(FunctionCallError::MissingFunction { name }) if name == "missing")
    );
    assert!(
        matches!(run_scalar(&artifacts, "helper"), Err(FunctionCallError::ArgumentCountMismatch { name, .. }) if name == "helper")
    );
    assert!(
        matches!(run_scalar(&artifacts, "object_result"), Err(FunctionCallError::UnsupportedResult { name, .. }) if name == "object_result")
    );
}

#[test]
fn session_reports_an_object_result_by_the_scalar_it_holds() {
    let artifacts = CompilerSession::compile_source(
        "scratch.loko",
        "define function integer() => <object>\n  42\nend;\n\
             define function float() => <object>\n  2.5\nend;\n\
             define function boolean() => <object>\n  #t\nend;\n\
             define function character() => <object>\n  'x'\nend;\n\
             define function string() => <object>\n  \"glass\"\nend;\n\
             define function boxed() => <object>\n  make(<box>)\nend;\n\
             define class <box> (<object>)\nend;",
        RuntimeMode::CompileOnly,
    );

    assert_eq!(artifacts.diagnostics, Vec::new());
    assert!(matches!(
        run_scalar(&artifacts, "integer"),
        Ok(FunctionValue::Integer(42))
    ));
    assert!(matches!(
        run_scalar(&artifacts, "float"),
        Ok(FunctionValue::Float(value)) if value == 2.5
    ));
    assert!(matches!(
        run_scalar(&artifacts, "boolean"),
        Ok(FunctionValue::Boolean(true))
    ));
    assert!(matches!(
        run_scalar(&artifacts, "character"),
        Ok(FunctionValue::Character('x'))
    ));
    assert!(matches!(
        run_scalar(&artifacts, "string"),
        Ok(FunctionValue::String(text)) if text == "glass"
    ));
    assert!(
        matches!(run_scalar(&artifacts, "boxed"), Err(FunctionCallError::UnsupportedResult { name, .. }) if name == "boxed")
    );
}

#[test]
fn session_passes_scalars_to_object_parameters_boxed() {
    let artifacts = CompilerSession::compile_source(
        "scratch.loko",
        "define function echo(x :: <object>)\n  x\nend;\n\
             define function inc(x :: <object>)\n  x + 1\nend;",
        RuntimeMode::CompileOnly,
    );

    assert_eq!(artifacts.diagnostics, Vec::new());
    let call = |name: &str, argument: FunctionValue| {
        artifacts
            .call_function(name, &[argument], None)
            .map(|outcome| outcome.value)
    };
    assert!(matches!(
        call("inc", FunctionValue::Integer(41)),
        Ok(FunctionValue::Integer(42))
    ));
    assert!(matches!(
        call("inc", FunctionValue::Float(1.5)),
        Ok(FunctionValue::Float(value)) if value == 2.5
    ));
    // A 32-bit integer boxes as the `<integer>` it is.
    assert!(matches!(
        call("echo", FunctionValue::U32(7)),
        Ok(FunctionValue::Integer(7))
    ));
    for value in [
        FunctionValue::Boolean(false),
        FunctionValue::Character('y'),
        FunctionValue::String("glass".into()),
        FunctionValue::SingleFloat(1.5),
    ] {
        assert_eq!(call("echo", value.clone()).ok(), Some(value));
    }
}

#[test]
fn session_calls_string_dispatchers_without_exposing_runtime_handles() {
    let artifacts = CompilerSession::compile_source(
        "commands.loko",
        "define function dispatch(command :: <string>) => <string>\n  \
               if (command = \"look\") \"a glasshouse\" else \"unknown command\" end\n\
             end;",
        RuntimeMode::CompileOnly,
    );

    assert_eq!(artifacts.diagnostics, Vec::new());
    let look = artifacts
        .call_function(
            "dispatch",
            &[FunctionValue::String("look".into())],
            Some(ExecutionTraceDetail::Boundaries),
        )
        .expect("string command should execute");
    assert_eq!(look.value, FunctionValue::String("a glasshouse".into()));
    let trace = look.trace.expect("requested trace should be present");
    let view = artifacts.execution_trace_view(&trace);
    assert_eq!(
        view.entry().and_then(|entry| entry.name()),
        Some("dispatch")
    );
    assert_eq!(view.arguments().len(), 1);
    assert!(view.activation_count() >= 1);

    let unknown = artifacts
        .call_function("dispatch", &[FunctionValue::String("dance".into())], None)
        .expect("fallback should execute");
    assert_eq!(
        unknown.value,
        FunctionValue::String("unknown command".into())
    );
    assert!(unknown.trace.is_none());

    assert!(matches!(
        artifacts.call_function("dispatch", &[FunctionValue::Integer(1)], None),
        Err(FunctionCallError::ArgumentTypeMismatch {
            index: 0,
            actual: FunctionValueKind::Integer,
            ..
        })
    ));
}

#[test]
fn float_to_integer_conversion_is_exact_or_signals() {
    let artifacts = CompilerSession::compile_source(
        "convert.loko",
        "define function to-integer(x :: <double-float>) => <integer>\n  as(<integer>, x)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let convert =
        |value: f64| artifacts.call_function("to-integer", &[FunctionValue::Float(value)], None);

    for (input, expected) in [(-0.0, 0), (3.0, 3), (-9.223372036854776e18, i64::MIN)] {
        assert!(
            matches!(convert(input), Ok(outcome) if outcome.value == FunctionValue::Integer(expected)),
            "{input} should convert to {expected}"
        );
    }
    // 2^63 saturates to `i64::MAX`, which converts back to 2^63.
    for input in [
        2.5,
        -0.5,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        9.223372036854776e18,
        -9.223372036854778e18,
    ] {
        assert!(
            matches!(
                convert(input),
                Err(FunctionCallError::UnhandledCondition {
                    type_error: Some(ref report),
                    ..
                }) if report.code == "type-error.range" && report.expected == "<integer>"
            ),
            "{input} should signal a range type error"
        );
    }
}

#[test]
fn integer_arithmetic_traps_on_overflow_at_the_fixnum_edges() {
    let artifacts = CompilerSession::compile_source(
        "overflow.loko",
        "define function add(a :: <integer>, b :: <integer>) => <integer>\n  a + b\nend;\n\
             define function sub(a :: <integer>, b :: <integer>) => <integer>\n  a - b\nend;\n\
             define function mul(a :: <integer>, b :: <integer>) => <integer>\n  a * b\nend;\n\
             define function neg(a :: <integer>) => <integer>\n  -a\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let call = |name: &str, args: &[i64]| {
        let args: Vec<_> = args.iter().copied().map(FunctionValue::Integer).collect();
        artifacts.call_function(name, &args, None)
    };

    for (name, args, expected) in [
        ("add", &[i64::MAX - 1, 1][..], i64::MAX),
        ("add", &[i64::MIN, 0][..], i64::MIN),
        ("sub", &[i64::MIN + 1, 1][..], i64::MIN),
        ("sub", &[-1, i64::MAX][..], i64::MIN),
        ("mul", &[i64::MIN, 1][..], i64::MIN),
        ("mul", &[i64::MAX, -1][..], i64::MIN + 1),
        ("neg", &[i64::MAX][..], i64::MIN + 1),
        ("neg", &[0][..], 0),
    ] {
        assert!(
            matches!(call(name, args), Ok(outcome) if outcome.value == FunctionValue::Integer(expected)),
            "{name}{args:?} should return {expected}"
        );
    }
    for (name, args) in [
        ("add", &[i64::MAX, 1][..]),
        ("add", &[i64::MIN, -1][..]),
        ("sub", &[i64::MIN, 1][..]),
        ("sub", &[0, i64::MIN][..]),
        ("mul", &[i64::MIN, -1][..]),
        ("mul", &[1 << 32, 1 << 31][..]),
        ("neg", &[i64::MIN][..]),
    ] {
        let Err(FunctionCallError::UnhandledCondition {
            type_error: Some(report),
            ..
        }) = call(name, args)
        else {
            panic!("{name}{args:?} should signal an overflow");
        };
        assert_eq!(report.code, "type-error.overflow");
    }
}

#[test]
fn integer_float_comparisons_are_exact() {
    extern crate std;
    use core::cmp::Ordering;

    let artifacts = CompilerSession::compile_source(
        "compare.loko",
        "define function lt(n :: <integer>, x :: <double-float>) => <boolean>\n  n < x\nend;\n\
             define function eq(n :: <integer>, x :: <double-float>) => <boolean>\n  n = x\nend;\n\
             define function ge(x :: <double-float>, n :: <integer>) => <boolean>\n  x >= n\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    // Independent reference: integral floats in range compare as i128;
    // fractional ones fall strictly between their floor and floor + 1.
    let reference = |n: i64, x: f64| -> Option<Ordering> {
        if x.is_nan() {
            return None;
        }
        if x >= 9_223_372_036_854_775_808.0 {
            return Some(Ordering::Less);
        }
        if x < -9_223_372_036_854_775_808.0 {
            return Some(Ordering::Greater);
        }
        let n = i128::from(n);
        let floor = std::primitive::f64::floor(x) as i128;
        if std::primitive::f64::fract(x) == 0.0 {
            Some(n.cmp(&floor))
        } else if n <= floor {
            Some(Ordering::Less)
        } else {
            Some(Ordering::Greater)
        }
    };
    let call =
        |name: &str, args: [FunctionValue; 2]| match artifacts.call_function(name, &args, None) {
            Ok(outcome) => outcome.value,
            Err(error) => panic!("{name}: {error}"),
        };
    let integers = [
        0,
        1,
        -1,
        3,
        (1 << 53) + 1,
        1 << 53,
        i64::MAX,
        i64::MAX - 1,
        i64::MIN,
        i64::MIN + 1,
    ];
    let floats = [
        0.0,
        -0.0,
        0.5,
        -0.5,
        2.5,
        3.0,
        9_007_199_254_740_992.0,
        9_007_199_254_740_994.0,
        9_223_372_036_854_775_808.0,
        -9_223_372_036_854_775_808.0,
        9_223_372_036_854_774_784.0,
        -9_223_372_036_854_777_856.0,
        1e300,
        -1e-300,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    for n in integers {
        for x in floats {
            let expected = reference(n, x);
            let (int, float) = (FunctionValue::Integer(n), FunctionValue::Float(x));
            assert_eq!(
                call("lt", [int.clone(), float.clone()]),
                FunctionValue::Boolean(expected == Some(Ordering::Less)),
                "{n} < {x}"
            );
            assert_eq!(
                call("eq", [int.clone(), float.clone()]),
                FunctionValue::Boolean(expected == Some(Ordering::Equal)),
                "{n} = {x}"
            );
            assert_eq!(
                call("ge", [float, int]),
                FunctionValue::Boolean(expected.is_some_and(Ordering::is_le)),
                "{x} >= {n}"
            );
        }
    }
}

#[test]
fn turn_stats_separate_allocation_from_survival() {
    let artifacts = CompilerSession::compile_source(
        "survival.loko",
        "define function main() => <string>\n  \
             concatenate(concatenate(\"a\", \"b\"), integer-to-string(42))\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let outcome = artifacts
        .call_function("main", &[], None)
        .expect("main should run");
    assert_eq!(outcome.value, FunctionValue::String("ab42".into()));
    let turn = outcome.turn;
    // Two literals, one intermediate, the integer text and the result.
    assert_eq!(turn.allocated.objects, 5);
    // Only the result string is reachable when the turn ends.
    assert_eq!(turn.reachable.objects, 1);
    assert!(turn.reachable.bytes < turn.allocated.bytes);
    assert!(turn.survival_ratio().is_some_and(|ratio| ratio < 0.5));
}

const TURN_PROGRAM: &str = "define class <cell> (<object>)\n  \
        slot value :: <integer>, init-value: 0;\nend;\n\
        define function churn(n :: <integer>, acc :: <integer>) => <integer>\n  \
        if (n = 0) acc else \
        churn(n - 1, acc + make(<cell>).value + score(concatenate(\"ab\", \"cd\"))) end\nend;\n\
        define function score(text :: <string>) => <integer>\n  \
        if (text = \"abcd\") 4 else 0 end\nend;\n\
        define function tag(n :: <integer>) => <boolean>\n  \
        if (n = 0) #ready = #ready else #other = #other end\nend;\n\
        define class <needy> (<cell>)\n  slot need :: <integer>;\nend;\n\
        define function twin(c :: <cell>) => <cell>\n  make(class-of(c))\nend;\n\
        define function tag-then-trap(n :: <integer>) => <integer>\n  \
        if (#fresh = #fresh) \
        twin(if (n = 0) make(<cell>) else make(<needy>, need: n) end).value else 0 end\nend;";

#[test]
fn runtime_turns_keep_the_heap_flat() {
    let artifacts =
        CompilerSession::compile_source("turns.loko", TURN_PROGRAM, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut runtime = artifacts.runtime().expect("tape is available");
    let empty = runtime.heap_stats();
    for _ in 0..20 {
        let outcome = runtime
            .call_function(
                &artifacts,
                "churn",
                &[FunctionValue::Integer(50), FunctionValue::Integer(0)],
                None,
            )
            .expect("churn should run");
        assert_eq!(outcome.value, FunctionValue::Integer(200));
        // Each turn allocates cells and concatenated strings, and none
        // survive. A literal's string is made once per turn.
        assert!(outcome.turn.allocated.objects >= 100);
        assert_eq!(outcome.turn.reachable, HeapStats::default());
        assert_eq!(runtime.heap_stats(), empty);
    }

    // Interned symbols are image state and persist across turns.
    runtime
        .call_function(&artifacts, "tag", &[FunctionValue::Integer(0)], None)
        .expect("tag should run");
    let tagged = runtime.heap_stats();
    assert_eq!(tagged.objects, empty.objects + 1);
    runtime
        .call_function(&artifacts, "tag", &[FunctionValue::Integer(0)], None)
        .expect("tag should run");
    assert_eq!(runtime.heap_stats(), tagged);
}

#[test]
fn runtime_turns_replay_deterministically() {
    let artifacts =
        CompilerSession::compile_source("turns.loko", TURN_PROGRAM, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let replay = || {
        let mut runtime = artifacts.runtime().expect("tape is available");
        let mut log = Vec::new();
        for (name, args) in [
            (
                "churn",
                &[FunctionValue::Integer(30), FunctionValue::Integer(0)][..],
            ),
            ("tag", &[FunctionValue::Integer(0)][..]),
            ("tag-then-trap", &[FunctionValue::Integer(1)][..]),
            ("tag", &[FunctionValue::Integer(1)][..]),
        ] {
            let outcome = runtime.call_function(&artifacts, name, args, None);
            log.push((
                outcome.as_ref().ok().map(|outcome| outcome.turn),
                runtime.heap_stats(),
            ));
        }
        log
    };
    assert_eq!(replay(), replay());
}

#[test]
fn trapped_turns_keep_only_their_interned_symbols() {
    let artifacts =
        CompilerSession::compile_source("turns.loko", TURN_PROGRAM, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut runtime = artifacts.runtime().expect("tape is available");
    runtime
        .call_function(&artifacts, "tag", &[FunctionValue::Integer(1)], None)
        .expect("tag should run");
    let before = runtime.heap_stats();
    let trapped = runtime.call_function(
        &artifacts,
        "tag-then-trap",
        &[FunctionValue::Integer(1)],
        None,
    );
    assert!(matches!(trapped, Err(FunctionCallError::Trap { .. })));
    // The trapped turn interned `#fresh`; the abort undoes everything
    // else but keeps the symbol, so its handle stays valid.
    let after = runtime.heap_stats();
    assert_eq!(after.objects, before.objects + 1);
    assert_eq!(after.boxed_values, before.boxed_values);
    // Trapping again finds `#fresh` already interned and leaves the heap
    // exactly as it was.
    let trapped = runtime.call_function(
        &artifacts,
        "tag-then-trap",
        &[FunctionValue::Integer(1)],
        None,
    );
    assert!(matches!(trapped, Err(FunctionCallError::Trap { .. })));
    assert_eq!(runtime.heap_stats(), after);

    // A runtime refuses artifacts with a different layout.
    let other = CompilerSession::compile_source(
        "other.loko",
        "define class <other> (<object>)\nend;\ndefine function main() => <integer>\n  1\nend;",
        RuntimeMode::CompileOnly,
    );
    assert!(matches!(
        runtime.call_function(&other, "main", &[], None),
        Err(FunctionCallError::RuntimeLayoutChanged)
    ));
}

#[test]
fn boxed_scalar_dispatch_keeps_the_heap_flat() {
    let artifacts = CompilerSession::compile_source(
        "boxing.loko",
        "define generic weigh(x);\n\
             define method weigh(x :: <integer>) => <integer>\n  x\nend;\n\
             define method weigh(x :: <double-float>) => <integer>\n  1\nend;\n\
             define function spin(n :: <integer>, acc :: <integer>) => <integer>\n  \
             if (n = 0) acc else spin(n - 1, acc + weigh(n) + weigh(0.5) + weigh(n * 2) + weigh(-1.5)) end\nend;\n\
             define function wide(n :: <integer>) => <integer>\n  weigh(n)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let spin = |n: i64| {
        artifacts
            .call_function(
                "spin",
                &[FunctionValue::Integer(n), FunctionValue::Integer(0)],
                None,
            )
            .expect("spin should run")
    };

    let few = spin(10);
    let many = spin(200);
    assert_eq!(few.value, FunctionValue::Integer(3 * 55 + 2 * 10));
    assert_eq!(many.value, FunctionValue::Integer(3 * 20_100 + 2 * 200));
    // 800 boxed arguments, and not one heap box.
    assert_eq!(many.turn.allocated, few.turn.allocated);
    assert_eq!(many.turn.allocated.boxed_values, 0);

    // Integers outside the immediate range still box exactly, on the heap.
    let wide = artifacts
        .call_function("wide", &[FunctionValue::Integer(i64::MAX)], None)
        .expect("wide should run");
    assert_eq!(wide.value, FunctionValue::Integer(i64::MAX));
    assert_eq!(wide.turn.allocated.boxed_values, 1);
}

#[test]
fn boxed_objects_and_booleans_keep_the_heap_flat() {
    let artifacts = CompilerSession::compile_source(
        "boxing.loko",
        "define class <point> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define generic keep(x);\n\
             define method keep(x :: <object>) => <object>\n  x\nend;\n\
             define function score(p :: <point>, flag :: <boolean>) => <integer>\n  \
             if (instance?(keep(p), <point>))\n    \
             if (instance?(keep(flag), <point>)) 0 else 1 end\n  \
             else\n    0\n  end\nend;\n\
             define function spin(n :: <integer>, p :: <point>, acc :: <integer>) => <integer>\n  \
             if (n = 0) acc else spin(n - 1, p, acc + score(p, n < 5) + score(p, #t)) end\nend;\n\
             define function main(n :: <integer>) => <integer>\n  spin(n, make(<point>), 0)\nend;\n\
             define function is-class(x :: <object>) => <integer>\n  \
             if (instance?(x, <string>)) 0 else 1 end\nend;\n\
             define function mop(n :: <integer>, acc :: <integer>) => <integer>\n  \
             if (n = 0) acc else \
             mop(n - 1, acc + is-class(class-direct-superclass(object-class(2.5)))) end\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let call = |name: &str, args: &[i64]| {
        let args: Vec<_> = args.iter().copied().map(FunctionValue::Integer).collect();
        artifacts
            .call_function(name, &args, None)
            .expect("call should run")
    };

    let few = call("main", &[10]);
    let many = call("main", &[200]);
    assert_eq!(few.value, FunctionValue::Integer(20));
    assert_eq!(many.value, FunctionValue::Integer(400));
    // 800 boxed objects and booleans: no boxes, and only the one point.
    assert_eq!(many.turn.allocated, few.turn.allocated);
    assert_eq!(many.turn.allocated.boxed_values, 0);

    // MOP queries still allocate metaobjects, but no box wrappers.
    let mop = call("mop", &[50, 0]);
    assert_eq!(mop.value, FunctionValue::Integer(50));
    assert_eq!(mop.turn.allocated.boxed_values, 0);
}

#[test]
fn integer_overflow_is_a_distinct_runtime_outcome() {
    let artifacts = CompilerSession::compile_source(
        "overflow.loko",
        "define function main()\n  9223372036854775807 + 1\nend;",
        RuntimeMode::RunMain,
    );
    let result = artifacts.runtime_result.expect("main should run");
    assert_eq!(result.code(), Some(DiagnosticCode::TypeErrorOverflow));
    let rendered = result.to_string();
    assert!(
        rendered.starts_with(
            "unhandled condition <type-error>: type-error.overflow: <integer> arithmetic \
                 on #[9223372036854775807, 1] overflows at typing:def"
        ),
        "{rendered}"
    );
}

#[test]
fn a_boxed_conversion_resumes_with_use_value_where_it_fails() {
    // A boxed `2.5` fails its conversion to `<integer>` in the
    // conversion's own branch, and a boxed string the cast every other
    // value takes; `use-value` continues each with a replacement.
    let artifacts = CompilerSession::compile_source(
        "convert.loko",
        "define function whole(x :: <object>) => <integer>\n  as(<integer>, x)\nend;\n\
             define function real(x :: <object>) => <double-float>\n  as(<double-float>, x)\nend;\n\
             define function main() => <integer>\n  \
             whole(2.5) + as(<integer>, real(\"text\"))\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut codes = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            let replacement = if report.code == "type-error.range" {
                Value::I64(40)
            } else {
                Value::F64(2.0)
            };
            codes.push(report.code);
            Choice::UseValue(vec![replacement])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(42), "{policy:?}");
        assert_eq!(codes, ["type-error.range", "type-error.cast"], "{policy:?}");
    }
}

#[test]
fn as_converts_a_boxed_number_and_checks_anything_else() {
    let artifacts = CompilerSession::compile_source(
        "unbox.loko",
        "define function as-float(x :: <object>) => <double-float>\n  as(<double-float>, x)\nend;\n\
             define function from-integer() => <double-float>\n  as-float(as(<object>, 7))\nend;\n\
             define function from-float() => <double-float>\n  as-float(as(<object>, 7.5))\nend;\n\
             define function from-text() => <double-float>\n  as-float(as(<object>, \"7\"))\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    assert_eq!(
        run_scalar(&artifacts, "from-float").ok(),
        Some(FunctionValue::Float(7.5))
    );
    assert_eq!(
        run_scalar(&artifacts, "from-integer").ok(),
        Some(FunctionValue::Float(7.0))
    );
    let Err(FunctionCallError::UnhandledCondition {
        type_error: Some(report),
        ..
    }) = run_scalar(&artifacts, "from-text")
    else {
        panic!("casting text to a float signals a type error");
    };
    assert_eq!(report.code, "type-error.cast");
    assert_eq!(report.expected, "<double-float>");
    assert_eq!(report.value, "\"7\"");
    assert!(report.site.starts_with("typing:def"), "{}", report.site);
}

struct CelsiusHandler;

impl HostFunctionHandler for CelsiusHandler {
    fn call(
        &mut self,
        _function: &sem::HostFunction,
        arguments: &[FunctionValue],
    ) -> Result<FunctionValue, HostFunctionFailure> {
        let [FunctionValue::Float(fahrenheit)] = arguments else {
            return Err(HostFunctionFailure::new("expected one float"));
        };
        Ok(FunctionValue::Float((fahrenheit - 32.0) * 5.0 / 9.0))
    }
}

#[test]
fn session_float_values_cross_call_and_host_boundaries() {
    let mut registry = sem::HostMetaRegistry::new();
    registry.add_function(sem::HostFunction::new(
        "to-celsius",
        alloc::vec![sem::HostValueKind::Float],
        sem::HostValueKind::Float,
    ));
    let artifacts = CompilerSession::compile_source_with_host_registry(
        "floats.loko",
        "define function identity(x :: <double-float>) => <double-float>\n  x\nend;\n\
             define function body-temperature() => <double-float>\n  to-celsius(98.6)\nend;",
        RuntimeMode::CompileOnly,
        &registry,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());

    let negative_zero = artifacts
        .call_function("identity", &[FunctionValue::Float(-0.0)], None)
        .expect("identity should run")
        .value;
    assert!(
        matches!(negative_zero, FunctionValue::Float(value) if value.to_bits() == (-0.0_f64).to_bits())
    );
    assert_eq!(negative_zero.to_string(), "-0.0");
    assert_eq!(negative_zero.kind(), FunctionValueKind::Float);
    let nan = artifacts
        .call_function("identity", &[FunctionValue::Float(f64::NAN)], None)
        .expect("identity should run")
        .value;
    assert_ne!(nan, nan, "float results use IEEE equality");
    assert_eq!(nan.to_string(), "nan");
    assert!(matches!(
        artifacts.call_function("identity", &[FunctionValue::Integer(1)], None),
        Err(FunctionCallError::ArgumentTypeMismatch {
            actual: FunctionValueKind::Integer,
            ..
        })
    ));

    let celsius = artifacts
        .call_function_with_host("body-temperature", &[], None, &mut CelsiusHandler)
        .expect("host call should run")
        .value;
    assert_eq!(celsius, FunctionValue::Float((98.6 - 32.0) * 5.0 / 9.0));
}

/// Packs a colour from three channels, as a graphics host would.
struct PackHandler;

impl HostFunctionHandler for PackHandler {
    fn call(
        &mut self,
        _function: &sem::HostFunction,
        arguments: &[FunctionValue],
    ) -> Result<FunctionValue, HostFunctionFailure> {
        let [
            FunctionValue::U32(red),
            FunctionValue::I32(green),
            FunctionValue::SingleFloat(blue),
        ] = arguments
        else {
            return Err(HostFunctionFailure::new("expected u32, i32, single-float"));
        };
        let green = u32::try_from(*green).map_err(|_| HostFunctionFailure::new("green"))?;
        // The test channel is in 0.0..=1.0.
        let blue = (blue * 255.0) as u32;
        Ok(FunctionValue::U32(red << 16 | green << 8 | blue))
    }
}

#[test]
fn session_32_bit_values_cross_call_and_host_boundaries() {
    let mut registry = sem::HostMetaRegistry::new();
    registry.add_function(sem::HostFunction::new(
        "pack",
        alloc::vec![
            sem::HostValueKind::U32,
            sem::HostValueKind::I32,
            sem::HostValueKind::SingleFloat,
        ],
        sem::HostValueKind::U32,
    ));
    let artifacts = CompilerSession::compile_source_with_host_registry(
        "colour.loko",
        "define function same-i32(x :: <i32>) => <i32>\n  x\nend;\n\
             define function same-u32(x :: <u32>) => <u32>\n  x\nend;\n\
             define function same-single(x :: <single-float>) => <single-float>\n  x\nend;\n\
             define function orange() => <u32>\n  pack(255, 128, 0.0)\nend;",
        RuntimeMode::CompileOnly,
        &registry,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let call = |name: &str, argument: FunctionValue| {
        artifacts
            .call_function(name, &[argument], None)
            .expect("call should run")
            .value
    };
    assert_eq!(
        call("same-i32", FunctionValue::I32(i32::MIN)),
        FunctionValue::I32(i32::MIN)
    );
    assert_eq!(
        call("same-u32", FunctionValue::U32(u32::MAX)),
        FunctionValue::U32(u32::MAX)
    );
    let single = call("same-single", FunctionValue::SingleFloat(0.1));
    assert_eq!(single, FunctionValue::SingleFloat(0.1));
    assert_eq!(single.kind(), FunctionValueKind::SingleFloat);
    assert_eq!(single.to_string(), "0.1f32");
    // 32-bit kinds are distinct from their 64-bit relatives.
    assert!(matches!(
        artifacts.call_function("same-u32", &[FunctionValue::Integer(1)], None),
        Err(FunctionCallError::ArgumentTypeMismatch {
            actual: FunctionValueKind::Integer,
            ..
        })
    ));

    let orange = artifacts
        .call_function_with_host("orange", &[], None, &mut PackHandler)
        .expect("host call should run")
        .value;
    assert_eq!(orange, FunctionValue::U32(0x00FF_8000));
    assert_eq!(orange.to_string(), "16744448u32");
}

#[derive(Default)]
struct RecordingHostFunctionHandler {
    descriptions: Vec<String>,
}

impl HostFunctionHandler for RecordingHostFunctionHandler {
    fn call(
        &mut self,
        function: &sem::HostFunction,
        arguments: &[FunctionValue],
    ) -> Result<FunctionValue, HostFunctionFailure> {
        if function.name != "propose-description" {
            return Err(HostFunctionFailure::new("unexpected host function"));
        }
        let [FunctionValue::String(description)] = arguments else {
            return Err(HostFunctionFailure::new("expected one string"));
        };
        self.descriptions.push(description.clone());
        Ok(FunctionValue::Boolean(true))
    }
}

#[test]
fn session_executes_declared_scalar_host_functions_through_a_handler() {
    let mut registry = sem::HostMetaRegistry::new();
    registry.add_function(sem::HostFunction::new(
        "propose-description",
        alloc::vec![sem::HostValueKind::String],
        sem::HostValueKind::Boolean,
    ));
    let artifacts = CompilerSession::compile_source_with_host_registry(
        "commands.loko",
        "define function dispatch(command :: <string>) => <string>\n  \
               if (command = \"describe\")\n    \
                 if (propose-description(\"a luminous glasshouse\")) \
                   \"accepted\" else \"rejected\" end\n  \
               else \"unknown\" end\n\
             end;",
        RuntimeMode::CompileOnly,
        &registry,
    );

    assert_eq!(artifacts.diagnostics, Vec::new());
    assert_eq!(artifacts.sem.host_functions.len(), 1);
    let host_object = eop_object(
        &artifacts.environment_objects(),
        "host-function:propose-description",
    )
    .clone();
    assert_eq!(host_object.kind, EnvironmentKind::HostFunction);
    assert_eq!(host_object.origin, EnvironmentOrigin::HostBacked);
    assert_eq!(host_object.storage, EnvironmentStorage::HostRegistry);
    assert!(
        artifacts
            .dump_stage(DumpStage::Sem)
            .contains("host-call h0")
    );
    assert!(
        artifacts
            .dump_stage(DumpStage::Lowered)
            .contains("host.call h0 propose-description")
    );
    let tape = artifacts.dump_stage(DumpStage::Tape);
    assert!(tape.contains("propose-description"), "{tape}");

    let mut handler = RecordingHostFunctionHandler::default();
    let outcome = artifacts
        .call_function_with_host(
            "dispatch",
            &[FunctionValue::String("describe".into())],
            Some(ExecutionTraceDetail::Boundaries),
            &mut handler,
        )
        .expect("declared host function should execute");
    assert_eq!(outcome.value, FunctionValue::String("accepted".into()));
    assert_eq!(handler.descriptions, ["a luminous glasshouse"]);
    let trace = outcome.trace.expect("trace was requested");
    let proposal = artifacts
        .execution_trace_view(&trace)
        .host_calls()
        .find(|call| call.symbol == Some("propose-description"))
        .expect("the declared host call is recorded");
    assert!(matches!(
        proposal.outcome,
        recording::HostOutcome::Returned {
            values: [recording::RecordedValue::Bool(true)],
            ..
        }
    ));
    assert_eq!(proposal.location.function.name(), Some("dispatch"));

    let Err(FunctionCallError::HostFunctionFailed {
        name,
        failure,
        trace: Some(trace),
    }) = artifacts.call_function(
        "dispatch",
        &[FunctionValue::String("describe".into())],
        Some(ExecutionTraceDetail::Boundaries),
    )
    else {
        panic!("an unhandled host function should fail with a trace");
    };
    assert_eq!(name, "propose-description");
    assert_eq!(failure.message(), "no host-function handler was provided");
    let view = artifacts.execution_trace_view(&trace);
    let failed = view.host_calls().last().expect("failed call is recorded");
    assert_eq!(failed.symbol, Some("propose-description"));
    assert!(matches!(failed.outcome, recording::HostOutcome::Failed(_)));
    assert!(matches!(
        view.outcome().map(|outcome| outcome.result),
        Some(recording::Outcome::Trapped(_))
    ));

    let conflict = CompilerSession::compile_source_with_host_registry(
        "conflict.loko",
        "define function propose-description(value :: <string>) => <boolean>\n  #t\nend;",
        RuntimeMode::CompileOnly,
        &registry,
    );
    assert!(
        conflict
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::DuplicateDefinition)
    );
}

#[test]
fn typing_decisions_link_dispatch_sites_by_owner_and_site() {
    // Each `make` runs the slot's default, whose call belongs to the
    // slot, as a constant's call belongs to the constant.
    let source = "define class <shape> (<object>)\nend;\n\
            define class <circle> (<shape>)\nend;\n\
            define generic area(x);\n\
            define method area(c :: <circle>) => <integer>\n  7\nend;\n\
            define class <holder> (<object>)\n  \
            slot size :: <integer> = area(make(<circle>));\nend;\n\
            define constant $seven :: <integer> = area(make(<circle>));\n\
            define function main() => <integer>\n  \
            let first = make(<holder>);\n  let second = make(<holder>);\n  \
            first.size + second.size + $seven\nend;";
    let artifacts =
        CompilerSession::compile_source("shared.loko", source, RuntimeMode::CompileOnly);
    assert!(
        artifacts.diagnostics.is_empty(),
        "{:?}",
        artifacts.diagnostics
    );
    let sites = artifacts.dispatch_sites();
    let labels = sites
        .iter()
        .map(|site| {
            (
                site.id.as_str(),
                site.owner.kind,
                site.owner.name.as_str(),
                site.site,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            (
                "dispatch:d0",
                DispatchSiteOwnerKind::Constant,
                "$seven",
                sem::SiteId(0)
            ),
            (
                "dispatch:d1",
                DispatchSiteOwnerKind::Slot,
                "<holder>.size",
                sem::SiteId(0)
            ),
        ]
    );

    let decisions = artifacts
        .typing
        .decisions()
        .filter(|decision| decision.check == typing::TypingCheck::Dispatch)
        .collect::<Vec<_>>();
    assert_eq!(decisions.len(), 2);
    for (decision, site) in decisions.iter().zip(["dispatch:d0", "dispatch:d1"]) {
        let id = typing_decision_object_id(decision);
        assert_eq!(id, format!("typing:{}:{}", decision.owner, decision.site),);
        let explanation = artifacts.explain_typing(&id).expect("decision");
        assert!(
            explanation.contains(&format!("dispatch-site: {site}\n")),
            "{explanation}"
        );
    }
    assert!(
        explain_dispatch_site(&artifacts, &sites[1]).contains(&format!(
            "definition={} site=s0\n",
            sites[1].owner.definition
        ))
    );

    // The slot object names its default's claims, labeled as the slot.
    let holder = artifacts
        .sem
        .classes
        .iter()
        .position(|class| class.name == "<holder>")
        .expect("holder");
    let report = artifacts
        .claim_report(
            &format!("slot:c{holder}.s0"),
            crate::claims::ClaimDetail::Summary,
        )
        .expect("slot default claims");
    assert_eq!(report.definition, sites[1].owner.definition);
    assert_eq!(report.label, "slot default <holder>.size");
    assert_eq!(report.tally.sites, 1);
    assert!(
        dump_sem(&artifacts.sem).contains("    default code\n"),
        "the sem dump shows the default's code"
    );
}

#[test]
fn dispatch_sites_include_calls_inside_closures() {
    let source = "define class <shape> (<object>)\nend;\n\
            define class <circle> (<shape>)\nend;\n\
            define generic area(x);\n\
            define method area(c :: <circle>) => <integer>\n  7\nend;\n\
            define function main() => <integer>\n  \
            let f :: <callable> = method () => <integer>\n    area(make(<circle>))\n  end;\n  \
            area(make(<circle>))\nend;";
    let artifacts =
        CompilerSession::compile_source("closure.loko", source, RuntimeMode::CompileOnly);
    assert!(
        artifacts.diagnostics.is_empty(),
        "{:?}",
        artifacts.diagnostics
    );
    let sites = artifacts.dispatch_sites();
    let owners = sites
        .iter()
        .map(|site| (site.owner.name.as_str(), site.site))
        .collect::<Vec<_>>();
    assert_eq!(owners, [("main", sem::SiteId(0)), ("main", sem::SiteId(1))]);
    for decision in artifacts.typing.decisions() {
        let explanation = artifacts
            .explain_typing(&typing_decision_object_id(decision))
            .expect("decision");
        assert!(
            explanation.contains("dispatch-site: dispatch:d"),
            "{explanation}"
        );
        assert!(
            explanation.contains("because #0: constructed@"),
            "{explanation}"
        );
    }
}

#[test]
fn dispatch_sites_explain_exact_class_selection() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);
    let sites = artifacts.dispatch_sites();

    assert_eq!(sites.len(), 1);
    let site = &sites[0];
    assert_eq!(site.id, "dispatch:d0");
    assert_eq!(site.owner.name, "main");
    assert_eq!(site.owner.kind, DispatchSiteOwnerKind::Function);
    assert_eq!(
        site.exact_static_class,
        Some(class_id(&artifacts, "<circle>"))
    );
    assert!(!site.runtime_needed);
    assert_eq!(
        site.selected_method,
        Some(method_for_class(&artifacts, "<circle>"))
    );
    assert_eq!(site.applicable.len(), 1);
    assert!(site.rejected.is_empty());
    assert!(
        site.related_artifacts
            .iter()
            .any(|report| matches!(report.artifact, QueryArtifact::MethodLookup(_)))
    );
    assert!(
        site.related_artifacts
            .iter()
            .any(|report| matches!(report.artifact, QueryArtifact::GenericDispatcher(_)))
    );
    assert!(
        site.related_artifacts
            .iter()
            .any(|report| report.artifact == QueryArtifact::LoweredModule)
    );
    assert!(
        site.related_artifacts
            .iter()
            .any(|report| report.artifact == QueryArtifact::TapeProgram)
    );

    let list = artifacts.dump_dispatch_sites();
    assert!(list.contains("dispatch:d0"));
    assert!(list.contains("static-args=(object(<circle>))"));
    let explanation = artifacts
        .explain_dispatch_site("dispatch:d0")
        .expect("dispatch site should exist");
    assert!(explanation.contains("owner: function main"));
    assert!(explanation.contains("generic: g0:area"));
    assert!(explanation.contains("static-kinds: (object(<circle>))"));
    assert!(explanation.contains("runtime-needed: false"));
    assert!(explanation.contains("selected"));
    assert!(explanation.contains("dispatcher: area#dispatch"));
    assert!(explanation.contains("related artifacts:"));
}

#[test]
fn dispatch_sites_choose_child_before_parent() {
    let source = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                      define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                      define generic score(x :: <shape>) => <integer>;\n\
                      define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
                      define method score(c :: <circle>) => <integer>\n  c.radius\nend;\n\
                      define function main()\n  score(make(<circle>))\nend;";
    let artifacts = CompilerSession::compile_source("score.loko", source, RuntimeMode::CompileOnly);
    let site = artifacts.dispatch_site("dispatch:d0").expect("site exists");

    assert_eq!(
        site.exact_static_class,
        Some(class_id(&artifacts, "<circle>"))
    );
    assert_eq!(
        site.selected_method,
        Some(method_for_class(&artifacts, "<circle>"))
    );
    assert_eq!(site.applicable.len(), 2);
    assert!(site.applicable[0].selected);
    assert_eq!(
        site.applicable[0].specializer,
        class_id(&artifacts, "<circle>")
    );
    assert_eq!(
        site.applicable[1].specializer,
        class_id(&artifacts, "<shape>")
    );
    assert!(!site.applicable[1].runtime_only);
    let explanation = artifacts.explain_dispatch_site("dispatch:d0").unwrap();
    assert!(explanation.contains("m1:score(c2:<circle>)"));
    assert!(explanation.contains("m0:score(c1:<shape>)"));
    assert!(explanation.contains("shadowed"));
}

#[test]
fn dispatch_sites_mark_parent_typed_calls_runtime_needed() {
    let source = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                      define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                      define generic score(x :: <shape>) => <integer>;\n\
                      define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
                      define method score(c :: <circle>) => <integer>\n  c.radius\nend;\n\
                      define function call-score(s :: <shape>) => <integer>\n  score(s)\nend;";
    let artifacts = CompilerSession::compile_source("score.loko", source, RuntimeMode::CompileOnly);
    let site = artifacts.dispatch_site("dispatch:d0").expect("site exists");

    assert_eq!(
        site.static_argument_kind,
        Some(sem::ValueKind::Object(class_id(&artifacts, "<shape>")))
    );
    assert_eq!(site.exact_static_class, None);
    assert!(site.runtime_needed);
    assert_eq!(site.selected_method, None);
    assert_eq!(site.applicable.len(), 2);
    assert!(
        site.applicable
            .iter()
            .all(|candidate| candidate.runtime_only)
    );
    let explanation = artifacts.explain_dispatch_site("dispatch:d0").unwrap();
    assert!(explanation.contains("runtime-needed: true"));
    assert!(explanation.contains("selected: runtime-needed"));
}

#[test]
fn dispatch_sites_report_rejected_sibling_methods() {
    let source = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                      define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                      define class <square> (<shape>)\n  slot side :: <integer>, init-value: 3;\nend;\n\
                      define generic area(x :: <shape>) => <integer>;\n\
                      define method area(c :: <circle>) => <integer>\n  c.radius\nend;\n\
                      define method area(s :: <square>) => <integer>\n  s.side\nend;\n\
                      define function main()\n  area(make(<circle>))\nend;";
    let artifacts = CompilerSession::compile_source("area.loko", source, RuntimeMode::CompileOnly);
    let site = artifacts.dispatch_site("dispatch:d0").expect("site exists");

    assert_eq!(
        site.selected_method,
        Some(method_for_class(&artifacts, "<circle>"))
    );
    assert!(site.rejected.iter().any(|rejected| {
        rejected.specializer == class_id(&artifacts, "<square>")
            && rejected.reason.contains("disjoint")
    }));
    let explanation = artifacts.explain_dispatch_site("dispatch:d0").unwrap();
    assert!(explanation.contains("rejected methods:"));
    assert!(explanation.contains("c3:<square>"));
    assert!(explanation.contains("disjoint"));
}

#[test]
fn dispatch_site_ids_survive_harmless_trivia_edits() {
    let before = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);
    let after = CompilerSession::compile_source(
        "area.loko",
        "\n// same dispatch with harmless trivia\n\
             define class <circle>   (   <object>   )\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius   *   c.radius\nend;\n\
             define function main()\n  area( make( <circle>, radius: 10 ) )\nend;",
        RuntimeMode::CompileOnly,
    );
    let before_sites = before.dispatch_sites();
    let after_sites = after.dispatch_sites();

    assert_eq!(before_sites.len(), 1);
    assert_eq!(after_sites.len(), 1);
    assert_eq!(before_sites[0].id, after_sites[0].id);
    assert_eq!(before_sites[0].key, after_sites[0].key);
}

#[test]
fn dispatch_explanations_change_with_method_and_class_facts() {
    let before = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                      define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                      define generic score(x :: <object>) => <integer>;\n\
                      define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
                      define function main()\n  score(make(<circle>))\nend;";
    let with_child = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                          define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                          define generic score(x :: <object>) => <integer>;\n\
                          define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
                          define method score(c :: <circle>) => <integer>\n  c.radius\nend;\n\
                          define function main()\n  score(make(<circle>))\nend;";
    let class_changed = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                             define class <circle> (<object>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                             define generic score(x :: <object>) => <integer>;\n\
                             define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
                             define method score(c :: <circle>) => <integer>\n  c.radius\nend;\n\
                             define function main()\n  score(make(<circle>))\nend;";

    let before = CompilerSession::compile_source("score.loko", before, RuntimeMode::CompileOnly);
    let with_child =
        CompilerSession::compile_source("score.loko", with_child, RuntimeMode::CompileOnly);
    let class_changed =
        CompilerSession::compile_source("score.loko", class_changed, RuntimeMode::CompileOnly);

    let before_site = before.dispatch_site("dispatch:d0").expect("site exists");
    let with_child_site = with_child
        .dispatch_site("dispatch:d0")
        .expect("site exists");
    let class_changed_site = class_changed
        .dispatch_site("dispatch:d0")
        .expect("site exists");

    assert_eq!(
        before_site.selected_method,
        Some(method_for_class(&before, "<shape>"))
    );
    assert_eq!(
        with_child_site.selected_method,
        Some(method_for_class(&with_child, "<circle>"))
    );
    assert!(class_changed_site.rejected.iter().any(|rejected| {
        rejected.specializer == class_id(&class_changed, "<shape>")
            && rejected.reason.contains("disjoint")
    }));

    let diff = CompilerSession::diff(&before, &with_child);
    let generic = with_child.sem.generics[0].definition;
    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Method
            && change.change == DefinitionChangeKind::Added
    }));
    assert!(
        diff.affected
            .iter()
            .any(|report| report.artifact == QueryArtifact::GenericDispatcher(generic))
    );
}

#[test]
fn session_projects_structured_eop_records() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::RunMain);
    let objects = artifacts.environment_objects();

    let source = eop_object(&objects, &format!("source:{}", artifacts.source.id));
    assert_eq!(source.kind, EnvironmentKind::SourceFile);
    assert_eq!(source.origin, EnvironmentOrigin::SourceAuthored);
    assert_eq!(source.storage, EnvironmentStorage::SourceDefined);
    assert!(source.affordances.contains(EnvironmentAffordance::DumpEop));
    assert_eq!(source.source.source_file, Some(artifacts.source.id));
    assert_eq!(source.source.span, Some(Span::new(0, AREA.len())));
    assert_eq!(
        source.artifacts.keys,
        Vec::from([QueryArtifact::Source.key(artifacts.source.id)])
    );

    let grammar_registry = eop_object(&objects, "grammar-registry:session");
    assert_eq!(grammar_registry.kind, EnvironmentKind::GrammarRegistry);
    assert_eq!(
        grammar_registry.storage,
        EnvironmentStorage::FrontendRegistry
    );
    assert!(
        grammar_registry
            .affordances
            .contains(EnvironmentAffordance::ShowGrammarRegistry)
    );
    assert!(
        grammar_registry
            .inspection
            .detail
            .contains("environments=[base-loko,derived-host]")
    );
    assert!(
        grammar_registry
            .artifacts
            .keys
            .contains(&QueryArtifact::EnvironmentResolution.key(artifacts.source.id))
    );

    let registered_environment = eop_object(&objects, "registered-grammar-environment:base-loko");
    assert_eq!(
        registered_environment.kind,
        EnvironmentKind::RegisteredGrammarEnvironment
    );
    assert_eq!(
        registered_environment.storage,
        EnvironmentStorage::FrontendRegistry
    );
    assert!(
        registered_environment
            .artifacts
            .keys
            .contains(&QueryArtifact::GrammarStack.key(artifacts.source.id))
    );
    assert!(
        registered_environment
            .affordances
            .contains(EnvironmentAffordance::ShowGrammars)
    );

    let staged_adapter = eop_object(&objects, "staged-grammar-adapter:records");
    assert_eq!(staged_adapter.kind, EnvironmentKind::StagedGrammarAdapter);
    assert_eq!(staged_adapter.storage, EnvironmentStorage::FrontendRegistry);

    let grammar_extension = eop_object(&objects, "grammar-extension:records");
    assert_eq!(grammar_extension.kind, EnvironmentKind::GrammarExtension);
    assert!(
        grammar_extension
            .artifacts
            .keys
            .contains(&QueryArtifact::EnvironmentResolution.key(artifacts.source.id))
    );
    assert!(
        grammar_extension
            .affordances
            .contains(EnvironmentAffordance::ShowGrammarExtension)
    );

    let language_environment = eop_object(&objects, "language-environment:base-loko");
    assert_eq!(
        language_environment.kind,
        EnvironmentKind::LanguageEnvironment
    );
    assert!(
        language_environment
            .artifacts
            .keys
            .contains(&QueryArtifact::GrammarParse.key(artifacts.source.id))
    );
    assert!(
        language_environment
            .affordances
            .contains(EnvironmentAffordance::ShowGrammars)
    );

    let grammar = eop_object(&objects, "grammar:base-loko");
    assert_eq!(grammar.kind, EnvironmentKind::Grammar);
    assert!(
        grammar
            .artifacts
            .keys
            .contains(&QueryArtifact::GrammarStack.key(artifacts.source.id))
    );
    assert!(
        grammar
            .affordances
            .contains(EnvironmentAffordance::ShowGrammars)
    );
    assert!(
        grammar
            .affordances
            .contains(EnvironmentAffordance::ShowDirectRules)
    );
    assert!(
        grammar
            .affordances
            .contains(EnvironmentAffordance::ShowEffectiveRules)
    );

    let grammar_rule = eop_object(&objects, "grammar-rule:base-loko/function-definition");
    assert_eq!(grammar_rule.kind, EnvironmentKind::GrammarRule);
    assert!(
        grammar_rule
            .artifacts
            .keys
            .contains(&QueryArtifact::GrammarParse.key(artifacts.source.id))
    );

    let effective_rule = eop_object(
        &objects,
        "effective-grammar-rule:base-loko/function-definition",
    );
    assert_eq!(effective_rule.kind, EnvironmentKind::EffectiveGrammarRule);
    assert!(
        effective_rule
            .artifacts
            .keys
            .contains(&QueryArtifact::GrammarParse.key(artifacts.source.id))
    );

    let grammar_activation = eop_object(&objects, "grammar-activation:base-loko/source-file");
    assert_eq!(grammar_activation.kind, EnvironmentKind::GrammarActivation);
    assert_eq!(
        grammar_activation.source.source_file,
        Some(artifacts.source.id)
    );
    assert_eq!(
        grammar_activation.source.span,
        Some(Span::new(0, AREA.len()))
    );

    let root_class = eop_object(&objects, "class:c0");
    assert_eq!(root_class.kind, EnvironmentKind::Class);
    assert_eq!(root_class.origin, EnvironmentOrigin::CompilerGenerated);
    assert_eq!(root_class.storage, EnvironmentStorage::CachedArtifact);
    assert_eq!(root_class.presentation.title, "<object>");

    let class = eop_object(&objects, "class:c1");
    assert_eq!(class.kind, EnvironmentKind::Class);
    assert_eq!(class.origin, EnvironmentOrigin::SourceAuthored);
    assert_eq!(class.storage, EnvironmentStorage::SourceDefined);
    assert_eq!(
        class.source.definition,
        Some(artifacts.sem.classes[1].definition)
    );
    assert_eq!(class.source.span, Some(artifacts.sem.classes[1].span));
    assert!(
        class
            .artifacts
            .keys
            .contains(&QueryArtifact::Bind.key(artifacts.source.id))
    );
    assert!(
        class
            .affordances
            .contains(EnvironmentAffordance::ShowRuntimeLayout)
    );
    assert!(class.inspection.detail.contains("init-plan=[s0:radius"));
    assert!(
        class
            .inspection
            .detail
            .contains("accepted-keywords=[radius:]")
    );
    assert!(
        class
            .inspection
            .detail
            .contains("initialize-methods=deferred")
    );

    let slot = eop_object(&objects, "slot:c1.s0");
    assert_eq!(slot.kind, EnvironmentKind::Slot);
    assert!(
        slot.affordances
            .contains(EnvironmentAffordance::ShowAccessor)
    );

    let accessor = eop_object(&objects, "accessor:c1.s0");
    assert_eq!(accessor.kind, EnvironmentKind::Accessor);
    assert!(
        accessor
            .execution
            .as_ref()
            .is_some_and(|execution| execution.detail.contains("reads=slot:c1.s0"))
    );

    let generic = eop_object(&objects, "generic:g0");
    assert_eq!(generic.kind, EnvironmentKind::Generic);
    assert!(
        generic
            .affordances
            .contains(EnvironmentAffordance::AddMethod)
    );
    assert!(
        generic.artifacts.keys.contains(
            &QueryArtifact::GenericDispatcher(artifacts.sem.generics[0].definition)
                .key(artifacts.source.id)
        )
    );

    let method = eop_object(&objects, "method:m0");
    assert_eq!(method.kind, EnvironmentKind::Method);
    assert!(
        method
            .execution
            .as_ref()
            .is_some_and(|execution| execution.detail.contains("participates-in=generic:g0"))
    );
    assert!(
        method.artifacts.keys.contains(
            &QueryArtifact::MethodLowering(artifacts.sem.methods[0].definition)
                .key(artifacts.source.id)
        )
    );

    let function = eop_object(&objects, "function:f0");
    assert_eq!(function.kind, EnvironmentKind::Function);
    assert!(function.affordances.contains(EnvironmentAffordance::Run));

    let dispatch = eop_object(&objects, "dispatch:d0");
    assert_eq!(dispatch.kind, EnvironmentKind::DispatchSite);
    assert!(
        dispatch
            .affordances
            .contains(EnvironmentAffordance::ShowDispatch)
    );
    assert!(dispatch.inspection.detail.contains("generic=g0:area"));
    assert_eq!(
        dispatch.source.definition,
        Some(artifacts.sem.functions[0].definition)
    );
    assert!(
        dispatch
            .artifacts
            .keys
            .contains(&QueryArtifact::TapeProgram.key(artifacts.source.id))
    );

    let runtime_root_class = eop_object(&objects, "runtime-class:c0");
    assert_eq!(runtime_root_class.kind, EnvironmentKind::RuntimeLayoutRow);
    assert_eq!(runtime_root_class.presentation.title, "runtime <object>");

    let runtime_class = eop_object(&objects, "runtime-class:c1");
    assert_eq!(runtime_class.kind, EnvironmentKind::RuntimeLayoutRow);
    assert!(
        runtime_class
            .inspection
            .detail
            .contains("storage-kind=native")
    );

    assert!(
        objects
            .iter()
            .any(|object| object.kind == EnvironmentKind::Artifact
                && object.storage == EnvironmentStorage::CachedArtifact)
    );
}

#[test]
fn session_dumps_stages_for_selected_environment_objects() {
    let artifacts = CompilerSession::compile_source(
        "functions.loko",
        "define function answer()\n  42\nend;\n\
             define function other()\n  7\nend;",
        RuntimeMode::CompileOnly,
    );

    let sem = artifacts
        .dump_environment_object_stage("function:f0", DumpStage::Sem)
        .expect("function object should dump");
    assert!(sem.contains("sem object function:f0"));
    assert!(sem.contains("name: answer"));
    assert!(!sem.contains("name: other"));

    let lowered = artifacts
        .dump_environment_object_stage("function:f0", DumpStage::Lowered)
        .expect("function object should dump lowered");
    assert!(lowered.contains("lowered object function:f0"));
    assert!(lowered.contains("kind: function:f0"));

    let grammar = artifacts
        .dump_environment_object_stage("grammar:base-loko", DumpStage::Mop)
        .expect("grammar object should dump");
    assert!(grammar.contains("grammar grammar:base-loko"));
    assert!(grammar.contains("direct-rules:"));
    assert!(grammar.contains("base-loko/function-definition"));

    let grammar_rule = artifacts
        .dump_environment_object_stage("grammar-rule:base-loko/function-definition", DumpStage::Mop)
        .expect("grammar rule object should dump");
    assert!(grammar_rule.contains("grammar rule grammar-rule:base-loko/function-definition"));
    assert!(grammar_rule.contains("expression"));

    assert!(
        artifacts
            .dump_environment_object_stage("missing:object", DumpStage::Sem)
            .is_none()
    );
}

#[test]
fn session_dumps_semantic_objects_by_kind() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);

    let class = artifacts
        .dump_environment_object_stage("class:c1", DumpStage::Sem)
        .expect("class object should dump");
    assert!(class.contains("sem object class:c1"));
    assert!(class.contains("kind: class"));
    assert!(class.contains("effective-slots: 1"));
    assert!(class.contains("radius :: <integer>"));

    let generic = artifacts
        .dump_environment_object_stage("generic:g0", DumpStage::Sem)
        .expect("generic object should dump");
    assert!(generic.contains("kind: generic"));
    assert!(generic.contains("name: area"));
    assert!(generic.contains("dispatch-params:"));
    assert!(generic.contains("method:m0"));

    let method = artifacts
        .dump_environment_object_stage("method:m0", DumpStage::Sem)
        .expect("method object should dump");
    assert!(method.contains("kind: method"));
    assert!(method.contains("generic: g0 area"));
    assert!(method.contains("specializers: c1:<circle>"));

    let dispatch = artifacts
        .dump_environment_object_stage("dispatch:d0", DumpStage::Sem)
        .expect("dispatch object should dump");
    assert!(dispatch.contains("dispatch dispatch:d0"));
    assert!(dispatch.contains("generic: g0:area"));
    assert!(dispatch.contains("selected: m0:area(c1:<circle>)"));
}

#[test]
fn session_projects_staged_extension_records() {
    let source = "// grammar-activate: calculator\n\
                      // staged-loko: calculator\n\
                      main = 40 + 2\n\
                      // end-staged-loko\n";
    let artifacts =
        CompilerSession::compile_source("staged.loko", source, RuntimeMode::CompileOnly);
    let objects = artifacts.environment_objects();

    let activation = eop_object(&objects, "grammar-extension-activation:calculator/r0");
    assert_eq!(activation.kind, EnvironmentKind::GrammarExtensionActivation);
    assert!(
        activation
            .inspection
            .detail
            .contains("capabilities=[emit-frontend-forms]")
    );
    assert_eq!(activation.source.source_file, Some(artifacts.source.id));
    assert!(activation.source.span.is_some());
    assert!(
        activation
            .artifacts
            .keys
            .contains(&QueryArtifact::GrammarParse.key(artifacts.source.id))
    );

    let package = eop_object(&objects, "grammar-package:calculator");
    assert_eq!(package.kind, EnvironmentKind::GrammarPackage);
    assert!(
        package
            .inspection
            .detail
            .contains("resources=[grammars/calculator.grammar]")
    );

    let resource = eop_object(
        &objects,
        "grammar-resource:calculator/grammars/calculator.grammar",
    );
    assert_eq!(resource.kind, EnvironmentKind::GrammarResource);
    assert!(resource.inspection.detail.contains("rules=19"));

    let action = eop_object(&objects, "grammar-action:calculator/calculator-function");
    assert_eq!(action.kind, EnvironmentKind::GrammarAction);
    assert!(
        action
            .affordances
            .contains(EnvironmentAffordance::ShowAction)
    );
    assert!(
        action
            .affordances
            .contains(EnvironmentAffordance::ShowCaptures)
    );
    assert!(
        action
            .affordances
            .contains(EnvironmentAffordance::ShowActionOutput)
    );
    assert!(action.inspection.detail.contains("action=emit-function"));
    assert_eq!(action.source.source_file, Some(artifacts.source.id));
    assert!(action.source.span.is_some());

    let emission = eop_object(&objects, "grammar-extension-emission:calculator/r0/f0");
    assert_eq!(emission.kind, EnvironmentKind::GrammarExtensionEmission);
    assert!(
        emission
            .inspection
            .detail
            .contains("kind=frontend-function")
    );
    assert!(emission.inspection.detail.contains("generated=function:f0"));
    assert_eq!(emission.source.source_file, Some(artifacts.source.id));
    assert!(emission.source.span.is_some());

    let provenance = eop_object(
        &objects,
        "grammar-extension-provenance:calculator/r0/calculator-function",
    );
    assert_eq!(provenance.kind, EnvironmentKind::GrammarExtensionProvenance);
    assert!(provenance.inspection.detail.contains("nodes=1"));
    assert_eq!(provenance.source.source_file, Some(artifacts.source.id));
    assert!(provenance.source.span.is_some());

    let dump = artifacts.dump_grammar_extensions();
    assert!(dump.contains("grammar extensions"));
    assert!(dump.contains("grammar-extension:calculator"));
    assert!(dump.contains("grammar-extension-emission:calculator/r0/f0"));
    assert!(dump.contains("generated=function:f0"));
    assert!(
        artifacts
            .explain_grammar_extension("grammar-extension:calculator")
            .expect("extension descriptor explanation")
            .contains("capabilities emit-frontend-forms")
    );
    let emission_dump = artifacts
        .dump_environment_object_stage(
            "grammar-extension-emission:calculator/r0/f0",
            DumpStage::Mop,
        )
        .expect("extension emission object should dump");
    assert!(emission_dump.contains("grammar extension emission"));
    assert!(emission_dump.contains("generated function:f0"));

    let arguments = "grammar-action:calculator/argument-list";
    assert!(
        artifacts
            .explain_grammar_action(arguments)
            .unwrap()
            .contains("items capture-all-by-name(arg)")
    );
    assert!(
        artifacts
            .explain_grammar_action_captures(arguments)
            .unwrap()
            .contains("items captures all bindings arg")
    );

    let action_dump = artifacts
        .explain_grammar_action("grammar-action:calculator/calculator-function")
        .expect("grammar action should explain");
    assert!(action_dump.contains("name emit-function"));
    assert!(action_dump.contains("body capture(expression)"));
    assert!(
        artifacts
            .explain_grammar_action_output("grammar-action:calculator/calculator-function")
            .expect("grammar action output should explain")
            .contains("produces frontend function form")
    );
}

#[test]
fn session_lowers_staged_forms_directly_into_ast() {
    let source = "// grammar-activate: records\n\
                      // staged-loko: records\n\
                      record circle\n\
                        radius: <integer>\n\
                      end\n\
                      // end-staged-loko\n\
                      define function main()\n\
                        let c = make(<circle>, radius: 10);\n\
                        radius(c)\n\
                      end\n";
    let artifacts = CompilerSession::compile_source("records.loko", source, RuntimeMode::RunMain);

    assert!(matches!(
        artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(10)))
    ));
    assert_eq!(artifacts.diagnostics, Vec::new());
    assert!(
        artifacts
            .syntax
            .root
            .child_nodes(crate::syntax::CstKind::Class)
            .next()
            .is_none()
    );
    assert_eq!(artifacts.ast.classes.len(), 1);
    assert_eq!(artifacts.ast.classes[0].name, "<circle>");
    assert_eq!(artifacts.ast.classes[0].slots[0].name, "radius");
    assert_eq!(artifacts.sem.classes[0].name, "<object>");
    assert_eq!(artifacts.sem.classes[1].name, "<circle>");
}

#[test]
fn session_dumps_host_backed_metaobjects() {
    let mut registry = sem::HostMetaRegistry::new();
    registry.add_class(
        sem::HostClass::new("<rust-circle>").with_slot(sem::HostSlot::new(
            "radius",
            sem::ValueKind::I64,
            "<integer>",
        )),
    );
    let artifacts = CompilerSession::compile_source_with_host_registry(
        "host.loko",
        "define generic area(x :: <object>) => <integer>;\n\
             define method area(c :: <rust-circle>) => <integer>\n  c.radius * c.radius\nend;",
        RuntimeMode::CompileOnly,
        &registry,
    );

    assert_eq!(artifacts.diagnostics, Vec::new());
    let sem = artifacts.dump_stage(DumpStage::Sem);
    assert!(sem.contains("class c0"));
    assert!(sem.contains("<object> origin=object-root"));
    assert!(sem.contains("class c1"));
    assert!(sem.contains("origin=host-backed(hc0)"));
    assert!(sem.contains("slot s0"));
    assert!(sem.contains("origin=host-backed(hc0.hs0)"));
    let mop = artifacts.dump_stage(DumpStage::Mop);
    assert!(mop.contains("<rust-circle> origin=host-backed(hc0)"));
    assert!(mop.contains("runtime=host-backed"));
    assert!(mop.contains("storage=host-backed"));
    assert!(mop.contains(
            "m0 specializers=(c1:<rust-circle>) specializer-origins=(host-backed(hc0)) method-origin=source"
        ));
    let eop = artifacts.dump_stage(DumpStage::Eop);
    assert!(eop.contains("object class:c0"));
    assert!(eop.contains("origin=compiler-generated storage=cached-artifact"));
    assert!(eop.contains("object class:c1"));
    assert!(eop.contains("origin=host-backed storage=host-registry"));
    assert!(eop.contains("object slot:c1.s0"));
    assert!(eop.contains("storage=host-adapter"));
    assert!(eop.contains("object runtime-class:c1"));

    let objects = artifacts.environment_objects();
    let class = eop_object(&objects, "class:c1");
    assert_eq!(class.origin, EnvironmentOrigin::HostBacked);
    assert_eq!(class.storage, EnvironmentStorage::HostRegistry);
    let slot = eop_object(&objects, "slot:c1.s0");
    assert_eq!(slot.origin, EnvironmentOrigin::HostBacked);
    assert_eq!(slot.storage, EnvironmentStorage::HostAdapter);
}

struct ExampleHostProvider;

impl HostEnvironmentProvider for ExampleHostProvider {
    fn project_environment(&self, sink: &mut dyn EnvironmentObjectSink) {
        sink.emit(EnvironmentObject {
            id: EnvironmentObjectId::new("host:rust-circle"),
            kind: EnvironmentKind::HostObject,
            meta_class: "<host-object>".to_string(),
            origin: EnvironmentOrigin::HostProvided,
            storage: EnvironmentStorage::HostOwned,
            presentation: PresentationFacet::new("Rust circle instance"),
            source: SourceFacet::none(),
            documentation: DocumentationFacet::new(Vec::new()),
            artifacts: ArtifactFacet::new(Vec::new()),
            affordances: AffordanceFacet::new(Vec::from([
                EnvironmentAffordance::Inspect,
                EnvironmentAffordance::DumpEop,
                EnvironmentAffordance::ShowRuntimeLayout,
            ])),
            execution: None,
            inspection: InspectionFacet::new("provider=example type=RustCircle"),
            typing: None,
        });
    }
}

#[test]
fn host_environment_provider_projects_explicit_records() {
    let artifacts = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);
    let objects = artifacts.environment_objects_with_host(&ExampleHostProvider);

    let host = eop_object(&objects, "host:rust-circle");
    assert_eq!(host.kind, EnvironmentKind::HostObject);
    assert_eq!(host.origin, EnvironmentOrigin::HostProvided);
    assert_eq!(host.storage, EnvironmentStorage::HostOwned);
    assert!(host.affordances.contains(EnvironmentAffordance::DumpEop));
    assert!(host.inspection.detail.contains("type=RustCircle"));

    assert!(
        objects
            .iter()
            .any(|object| object.id.as_str() == "class:c0")
    );
}

#[test]
fn session_projects_structured_diagnostic_records() {
    let artifacts = CompilerSession::compile_source(
        "bad.loko",
        "define function main()\n  missing\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics.len(), 1);
    let diagnostic = &artifacts.diagnostics[0];
    assert_eq!(diagnostic.code, DiagnosticCode::UnresolvedLocal);
    assert!(
        diagnostic
            .args
            .iter()
            .any(|arg| arg.name == "local" && arg.value.render() == "missing")
    );

    let objects = artifacts.environment_objects();
    let diagnostic_object = eop_object(&objects, "diagnostic:d0");
    assert_eq!(diagnostic_object.kind, EnvironmentKind::Diagnostic);
    assert!(
        diagnostic_object
            .presentation
            .title
            .contains("sem.unresolved-local")
    );
    assert!(
        diagnostic_object
            .inspection
            .detail
            .contains("code=sem.unresolved-local")
    );
    assert!(
        diagnostic_object
            .inspection
            .detail
            .contains("args=[local=missing]")
    );
    assert!(!diagnostic_object.inspection.detail.contains("rendered="));
}

#[test]
fn session_diff_preserves_ids_for_harmless_edit() {
    let before = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);
    let after = CompilerSession::compile_source(
        "area.loko",
        "\n// same program with trivia edits\n\
             define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius   *   c.radius\nend;\n\
             define function main()\n  area(make(<circle>, radius: 10))\nend;",
        RuntimeMode::CompileOnly,
    );
    let diff = CompilerSession::diff(&before, &after);

    assert!(diff.changed.is_empty());
    assert!(diff.affected.is_empty());
    assert!(
        diff.preserved
            .iter()
            .any(|definition| definition.kind == DefinitionKind::Method)
    );
}

#[test]
fn session_diff_reports_focused_method_artifacts() {
    let before = CompilerSession::compile_source("area.loko", AREA, RuntimeMode::CompileOnly);
    let after = CompilerSession::compile_source(
        "area.loko",
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius + c.radius\nend;\n\
             define function main()\n  area(make(<circle>, radius: 10))\nend;",
        RuntimeMode::CompileOnly,
    );
    let diff = CompilerSession::diff(&before, &after);

    assert!(
        diff.changed
            .iter()
            .any(|change| change.definition.kind == DefinitionKind::Method
                && change.change == DefinitionChangeKind::Modified)
    );
    assert!(
        diff.affected
            .iter()
            .any(|report| matches!(report.artifact, QueryArtifact::MethodLookup(_)))
    );
    assert!(
        diff.affected
            .iter()
            .any(|report| matches!(report.artifact, QueryArtifact::TapeProgram))
    );
}

#[test]
fn incremental_first_compile_populates_cache_and_repeat_reuses_all() {
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", AREA);

    let first = session
        .compile(file, RuntimeMode::RunMain)
        .expect("source should exist");
    assert_eq!(first.recomputed_count(), first.reports.len());
    assert_eq!(first.reused_count(), 0);
    assert!(matches!(
        first.artifacts.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(100)))
    ));

    let second = session
        .compile(file, RuntimeMode::RunMain)
        .expect("source should exist");
    assert_eq!(second.reused_count(), second.reports.len());
    assert_eq!(second.recomputed_count(), 0);
}

#[test]
fn incremental_trivia_edit_reuses_most_artifacts() {
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", AREA);
    let _ = session
        .compile(file, RuntimeMode::RunMain)
        .expect("source should exist");

    let update = session
        .edit_and_compile(
            file,
            "\n// same definitions, with harmless trivia changes\n\
                 define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                 define generic area(x);\n\
                 define method area(c :: <circle>)\n  c.radius   *   c.radius\nend;\n\
                 define function main()\n  area(make(<circle>, radius: 10))\nend;",
            RuntimeMode::RunMain,
        )
        .expect("source should exist");
    let method = update.artifacts.sem.methods[0].definition;

    assert!(update.reused_count() > update.recomputed_count());
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(method)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(method)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::Source),
        Some(CacheAction::Recomputed)
    );
}

#[test]
fn incremental_method_body_edit_preserves_unrelated_method_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                      define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                      define function main()\n  area(make(<circle>, radius: 10))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  c.radius + c.radius\nend;\n\
                     define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                     define function main()\n  area(make(<circle>, radius: 10))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let circle = first.artifacts.sem.methods[0].definition;
    let square = first.artifacts.sem.methods[1].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");

    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(circle)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(circle)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
}

#[test]
fn incremental_branch_edit_recomputes_only_affected_method_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  if (c.radius > 0) c.radius * c.radius else 0 end\nend;\n\
                      define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                      define function main()\n  area(make(<circle>, radius: 10))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  if (c.radius > 0) c.radius + c.radius else 0 end\nend;\n\
                     define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                     define function main()\n  area(make(<circle>, radius: 10))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let circle = first.artifacts.sem.methods[0].definition;
    let square = first.artifacts.sem.methods[1].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");

    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(circle)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(circle)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
}

#[test]
fn incremental_restart_handler_edit_recomputes_only_affected_method_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                      define class <invalid-radius> (<object>)\n  slot fallback :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  handle if (c.radius < 0) signal(make(<invalid-radius>, fallback: 0)) else c.radius * c.radius end with restart e :: <invalid-radius> e.fallback end\nend;\n\
                      define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                      define function main()\n  area(make(<circle>, radius: 0 - 10))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                     define class <invalid-radius> (<object>)\n  slot fallback :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  handle if (c.radius < 0) signal(make(<invalid-radius>, fallback: 0)) else c.radius * c.radius end with restart e :: <invalid-radius> e.fallback + 1 end\nend;\n\
                     define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                     define function main()\n  area(make(<circle>, radius: 0 - 10))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let circle = first.artifacts.sem.methods[0].definition;
    let square = first.artifacts.sem.methods[1].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");

    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(circle)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(circle)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
}

#[test]
fn incremental_slot_type_edit_recomputes_dependent_artifacts() {
    let before = "define class <flag> (<object>)\n  slot value :: <boolean>;\nend;\n\
                      define generic score(x);\n\
                      define method score(f :: <flag>)\n  if (f.value) 1 else 0 end\nend;\n\
                      define function main()\n  score(make(<flag>, value: #t))\nend;";
    let after = "define class <flag> (<object>)\n  slot value :: <integer>;\nend;\n\
                     define generic score(x);\n\
                     define method score(f :: <flag>)\n  f.value\nend;\n\
                     define function main()\n  score(make(<flag>, value: 1))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("flag.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let method = first.artifacts.sem.methods[0].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Slot
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(method)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(method)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("value :: <integer>")
    );
}

#[test]
fn incremental_slot_keyword_edit_reuses_lowering_when_runtime_layout_is_unchanged() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>, init-keyword: radius:;\nend;\n\
                      define function main()\n  make(<circle>, radius: 10).radius\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>, init-keyword: r:;\nend;\n\
                     define function main()\n  make(<circle>, r: 10).radius\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("circle.loko", before);
    let _ = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Slot
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::Bind),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Reused)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("init-keyword: r:")
    );
}

#[test]
fn session_diff_preserves_ids_for_slot_declaration_trivia() {
    let before = CompilerSession::compile_source(
        "circle.loko",
        "define class <circle> (<object>)\n  slot radius :: <integer>, init-value: 10;\nend;\n\
             define function main()\n  make(<circle>).radius\nend;",
        RuntimeMode::CompileOnly,
    );
    let after = CompilerSession::compile_source(
        "circle.loko",
        "\n// same slot facts with trivia edits\n\
             define class <circle> (<object>)\n  slot radius   ::   <integer>,   init-value:   10;\nend;\n\
             define function main()\n  make(<circle>).radius\nend;",
        RuntimeMode::CompileOnly,
    );
    let diff = CompilerSession::diff(&before, &after);

    assert!(diff.changed.is_empty());
    assert!(diff.affected.is_empty());
    assert!(diff.preserved.iter().any(|definition| {
        definition.kind == DefinitionKind::Slot && definition.name == "<circle>.radius"
    }));
    assert_eq!(
        before.sem.classes[0].initialization_plan,
        after.sem.classes[0].initialization_plan
    );
    assert!(
        after
            .dump_stage(DumpStage::Sem)
            .contains("field s0 source=default")
    );
}

#[test]
fn session_diff_preserves_ids_for_superclass_trivia() {
    let before = CompilerSession::compile_source(
        "point.loko",
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<point>).x\nend;",
        RuntimeMode::CompileOnly,
    );
    let after = CompilerSession::compile_source(
        "point.loko",
        "\n// same inheritance facts with trivia edits\n\
             define class <shape> (<object>)\n  slot x   ::   <integer>, init-value: 1;\nend;\n\
             define class <point>   (   <shape>   )\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<point>).x\nend;",
        RuntimeMode::CompileOnly,
    );
    let diff = CompilerSession::diff(&before, &after);

    assert!(diff.changed.is_empty());
    assert!(diff.affected.is_empty());
    assert!(diff.preserved.iter().any(|definition| {
        definition.kind == DefinitionKind::Class && definition.name == "<point>"
    }));
}

#[test]
fn parent_slot_edit_affects_child_finalization_and_executable_artifacts() {
    let before = "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
                      define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
                      define function main()\n  make(<point>).x\nend;";
    let after = "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 3;\nend;\n\
                     define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
                     define function main()\n  make(<point>).x\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("point.loko", before);
    let _ = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Slot
            && change.definition.name == "<shape>.x"
            && change.change == DefinitionChangeKind::Modified
    }));
    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Class
            && change.definition.name == "<point>"
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Mop)
            .contains("source=inherited")
    );
}

#[test]
fn parent_method_edit_affects_subclass_dispatch_artifacts() {
    let before = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                      define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                      define generic score(x :: <shape>) => <integer>;\n\
                      define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
                      define function main()\n  score(make(<circle>))\nend;";
    let after = "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
                     define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
                     define generic score(x :: <shape>) => <integer>;\n\
                     define method score(s :: <shape>) => <integer>\n  s.size + 1\nend;\n\
                     define function main()\n  score(make(<circle>))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("score.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let method = first.artifacts.sem.methods[0].definition;
    let generic = first.artifacts.sem.generics[0].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");

    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLookup(method)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(method)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(method)),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::GenericDispatcher(generic)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
}

#[test]
fn child_slot_edit_does_not_mark_parent_definitions_changed() {
    let before = CompilerSession::compile_source(
        "point.loko",
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<point>).y\nend;",
        RuntimeMode::CompileOnly,
    );
    let after = CompilerSession::compile_source(
        "point.loko",
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 3;\nend;\n\
             define function main()\n  make(<point>).y\nend;",
        RuntimeMode::CompileOnly,
    );
    let diff = CompilerSession::diff(&before, &after);

    assert!(!diff.changed.iter().any(|change| {
        change.definition.name == "<shape>" || change.definition.name == "<shape>.x"
    }));
    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Slot && change.definition.name == "<point>.y"
    }));
}

#[test]
fn adding_subclass_preserves_parent_definition_ids() {
    let before = CompilerSession::compile_source(
        "shape.loko",
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define function main()\n  make(<shape>).x\nend;",
        RuntimeMode::CompileOnly,
    );
    let after = CompilerSession::compile_source(
        "shape.loko",
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<shape>).x\nend;",
        RuntimeMode::CompileOnly,
    );
    let diff = CompilerSession::diff(&before, &after);

    assert!(diff.preserved.iter().any(|definition| {
        definition.kind == DefinitionKind::Class && definition.name == "<shape>"
    }));
    assert!(diff.preserved.iter().any(|definition| {
        definition.kind == DefinitionKind::Slot && definition.name == "<shape>.x"
    }));
    assert!(!diff.changed.iter().any(|change| {
        change.definition.name == "<shape>" || change.definition.name == "<shape>.x"
    }));
    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Class
            && change.definition.name == "<point>"
            && change.change == DefinitionChangeKind::Added
    }));
}

#[test]
fn incremental_slot_init_value_edit_recomputes_executable_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>, init-value: 10;\nend;\n\
                      define function main()\n  make(<circle>).radius\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>, init-value: 11;\nend;\n\
                     define function main()\n  make(<circle>).radius\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("circle.loko", before);
    let _ = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Slot
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::Bind),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("init-value=yes")
    );
}

#[test]
fn incremental_slot_mutability_edit_recomputes_executable_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>, init-value: 10;\nend;\n\
                      define function main()\n  make(<circle>).radius\nend;";
    let after = "define class <circle> (<object>)\n  constant slot radius :: <integer>, init-value: 10;\nend;\n\
                     define function main()\n  make(<circle>).radius\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("circle.loko", before);
    let _ = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Slot
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::Bind),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("mutability=constant")
    );
}

const PICK_SHAPE: &str = "define class <shape> (<object>)\nend;\n\
        define class <circle> (<shape>)\nend;\n\
        define class <square> (<shape>)\nend;\n\
        define generic area(x);\n\
        define method area(c :: <circle>)\n  7\nend;\n\
        define function pick() => <shape>\n  make(<circle>)\nend;\n\
        define function main()\n  area(pick())\nend;\n\
        define function other()\n  area(make(<circle>))\nend;\n\
        define function quiet()\n  1\nend;";

fn function_definition(artifacts: &SessionArtifacts, name: &str) -> DefinitionId {
    artifacts
        .sem
        .functions
        .iter()
        .find(|function| function.name == name)
        .map(|function| function.definition)
        .expect("function should exist")
}

fn edit_pick_shape(edited: &str) -> IncrementalUpdate {
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("pick.loko", PICK_SHAPE);
    let first = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    assert!(first.artifacts.diagnostics.is_empty());
    let update = session
        .edit_and_compile(id, edited, RuntimeMode::CompileOnly)
        .expect("source exists");
    assert!(!update.artifacts.has_errors());
    update
}

#[test]
fn callee_body_edit_that_keeps_its_contract_leaves_caller_typing_alone() {
    let update = edit_pick_shape(&PICK_SHAPE.replace(
        "  make(<circle>)\nend;\ndefine function main",
        "  let made = make(<circle>);\n  made\nend;\ndefine function main",
    ));
    let pick = function_definition(&update.artifacts, "pick");
    let main = function_definition(&update.artifacts, "main");
    let diff = update.diff.as_ref().expect("second compile has a diff");
    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].definition.id, pick);

    let affected = |artifact| cache_report(&update, artifact).is_some_and(|r| r.affected);
    assert!(affected(QueryArtifact::DefinitionSem(pick)));
    assert!(affected(QueryArtifact::DefinitionTyping(pick)));
    assert!(affected(QueryArtifact::LoweredModule));
    // The contract was re-derived, kept its value, and stopped the drain.
    assert!(affected(QueryArtifact::Contract(pick)));
    assert_eq!(
        cache_action(&update, QueryArtifact::Contract(pick)),
        Some(CacheAction::Reused)
    );
    assert!(!affected(QueryArtifact::DefinitionTyping(main)));
    assert_eq!(
        cache_action(&update, QueryArtifact::DefinitionTyping(main)),
        Some(CacheAction::Reused)
    );

    // Definition-local, not a rebuild from the source.
    assert!(!affected(QueryArtifact::Bind));
    assert!(update.affected_count() < update.reports.len() / 2);
    let method = update.artifacts.sem.methods[0].definition;
    assert!(!affected(QueryArtifact::MethodLowering(method)));
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(method)),
        Some(CacheAction::Reused)
    );
}

#[test]
fn callee_contract_edit_marks_caller_typing_affected() {
    let update = edit_pick_shape(&PICK_SHAPE.replace(
        "define function pick() => <shape>",
        "define function pick() => <circle>",
    ));
    let pick = function_definition(&update.artifacts, "pick");
    let main = function_definition(&update.artifacts, "main");
    let other = function_definition(&update.artifacts, "other");
    let diff = update.diff.as_ref().expect("second compile has a diff");
    // Only the callee's sem output changed; the caller is reached through
    // the contract edge alone.
    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].definition.id, pick);

    let report = |artifact| cache_report(&update, artifact).expect("artifact report");
    assert!(report(QueryArtifact::Contract(pick)).affected);
    assert_eq!(
        report(QueryArtifact::Contract(pick)).action,
        CacheAction::Recomputed
    );
    assert!(report(QueryArtifact::DefinitionTyping(main)).affected);
    // The send in `main` is now proved: the decision really changed.
    assert_eq!(
        report(QueryArtifact::DefinitionTyping(main)).action,
        CacheAction::Recomputed
    );
    assert!(!report(QueryArtifact::DefinitionTyping(other)).affected);
    assert!(!report(QueryArtifact::Bind).affected);
}

/// A keyword's default runs in a hidden function of its own, which
/// callers that do not pass the keyword call, never inline: editing the
/// default changes only that function, while editing the keyword's type
/// changes the contracts its callers rely on.
#[test]
fn a_keyword_default_edit_changes_only_its_default_function() {
    const SCALE: &str = "define function scale(x :: <integer>, #key by :: <integer> = 2) => <integer>\n  \
            x * by\nend;\n\
            define function main() => <integer>\n  scale(3)\nend;\n\
            define function other() => <integer>\n  scale(3, by: 4)\nend;";
    let edit = |edited: &str| {
        let mut session = IncrementalCompilerSession::new();
        let id = session.add_source("scale.loko", SCALE);
        let first = session
            .compile(id, RuntimeMode::CompileOnly)
            .expect("source was just added");
        assert!(first.artifacts.diagnostics.is_empty());
        session
            .edit_and_compile(id, edited, RuntimeMode::CompileOnly)
            .expect("source exists")
    };

    let update = edit(&SCALE.replace("= 2)", "= 5)"));
    assert!(!update.artifacts.has_errors());
    let default = function_definition(&update.artifacts, "scale #key by");
    let main = function_definition(&update.artifacts, "main");
    let diff = update.diff.as_ref().expect("second compile has a diff");
    let changed = diff
        .changed
        .iter()
        .map(|change| change.definition.id)
        .collect::<Vec<_>>();
    assert_eq!(changed, vec![default]);
    let report = |update: &IncrementalUpdate, artifact| {
        cache_report(update, artifact)
            .expect("artifact report")
            .affected
    };
    assert!(report(&update, QueryArtifact::Contract(default)));
    assert!(!report(&update, QueryArtifact::DefinitionTyping(main)));

    let update = edit(&SCALE.replace(
        "by :: <integer> = 2",
        "by :: limited(<integer>, min: 0, max: 9) = 2",
    ));
    assert!(!update.artifacts.has_errors());
    let main = function_definition(&update.artifacts, "main");
    let other = function_definition(&update.artifacts, "other");
    assert!(report(&update, QueryArtifact::DefinitionTyping(main)));
    assert!(report(&update, QueryArtifact::DefinitionTyping(other)));
}

/// A send fills a generic's defaults the same way, so editing one
/// changes only the generic's default function.
#[test]
fn a_generic_keyword_default_edit_changes_only_its_default_function() {
    const AREA: &str = "define generic area(s, #key scale :: <integer> = 1) => <integer>;\n\
            define method area(s :: <integer>, #key scale :: <integer>) => <integer>\n  \
            s * scale\nend;\n\
            define function main() => <integer>\n  area(3)\nend;";
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("area.loko", AREA);
    let first = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    assert!(first.artifacts.diagnostics.is_empty());
    let update = session
        .edit_and_compile(id, &AREA.replace("= 1)", "= 4)"), RuntimeMode::CompileOnly)
        .expect("source exists");
    assert!(!update.artifacts.has_errors());
    let default = function_definition(&update.artifacts, "area #key scale");
    let main = function_definition(&update.artifacts, "main");
    let diff = update.diff.as_ref().expect("second compile has a diff");
    let changed = diff
        .changed
        .iter()
        .map(|change| change.definition.id)
        .collect::<Vec<_>>();
    assert_eq!(changed, vec![default]);
    let report = |artifact| cache_report(&update, artifact).expect("artifact report");
    assert!(!report(QueryArtifact::DefinitionTyping(main)).affected);
}

#[test]
fn a_range_only_edit_reports_what_assumed_the_range() {
    const RANGES: &str = "define class <dial> (<object>)\n  \
            slot level :: limited(<integer>, min: 1, max: 3), init-value: 1;\nend;\n\
            define generic scale(n :: limited(<integer>, min: 0, max: 9));\n\
            define method scale(n :: <integer>)\n  n\nend;\n\
            define function main()\n  scale(3) + make(<dial>).level\nend;\n\
            define function quiet()\n  1\nend;";
    let edit = |edited: &str| {
        let mut session = IncrementalCompilerSession::new();
        let id = session.add_source("ranges.loko", RANGES);
        let first = session
            .compile(id, RuntimeMode::CompileOnly)
            .expect("source was just added");
        assert!(first.artifacts.diagnostics.is_empty());
        let update = session
            .edit_and_compile(id, edited, RuntimeMode::CompileOnly)
            .expect("source exists");
        assert!(!update.artifacts.has_errors());
        update
    };
    let changed = |update: &IncrementalUpdate| {
        let mut names = update
            .diff
            .as_ref()
            .expect("a diff")
            .changed
            .iter()
            .map(|change| change.definition.name.clone())
            .collect::<Vec<_>>();
        names.sort();
        names
    };

    // Widening the slot changes the slot, its class and every reader.
    let update = edit(&RANGES.replace("min: 1, max: 3)", "min: 1, max: 5)"));
    assert!(
        changed(&update).contains(&"<dial>.level".to_string()),
        "{:?}",
        changed(&update)
    );
    let slot = update
        .artifacts
        .sem
        .classes
        .iter()
        .find(|class| class.name == "<dial>")
        .expect("dial")
        .direct_slots[0]
        .definition;
    let affected = |update: &IncrementalUpdate, artifact| {
        cache_report(update, artifact).is_some_and(|report| report.affected)
    };
    assert!(affected(&update, QueryArtifact::Contract(slot)));
    let main = function_definition(&update.artifacts, "main");
    assert!(affected(&update, QueryArtifact::DefinitionTyping(main)));

    // Widening the generic's parameter changes what its method assumes.
    let update = edit(&RANGES.replace("min: 0, max: 9)", "min: 0, max: 99)"));
    let method = update
        .artifacts
        .sem
        .methods
        .iter()
        .find(|method| method.origin == sem::MethodOrigin::Source)
        .expect("scale's method")
        .definition;
    assert!(affected(&update, QueryArtifact::DefinitionTyping(method)));
    assert!(affected(&update, QueryArtifact::MethodLowering(method)));
    let main = function_definition(&update.artifacts, "main");
    let quiet = function_definition(&update.artifacts, "quiet");
    assert!(affected(&update, QueryArtifact::DefinitionTyping(main)));
    assert!(!affected(&update, QueryArtifact::DefinitionTyping(quiet)));
}

/// A sealed `<shape>` that `main` dispatches over, and a bystander.
const SEALED_PICK: &str = "define sealed abstract class <shape> (<object>)\nend;\n\
        define sealed class <circle> (<shape>)\nend;\n\
        define sealed class <square> (<shape>)\nend;\n\
        define generic area(x);\n\
        define method area(c :: <circle>)\n  7\nend;\n\
        define method area(s :: <square>)\n  4\nend;\n\
        define function main(s :: <shape>)\n  area(s)\nend;\n\
        define function quiet(c :: <circle>)\n  1\nend;";

fn edit_sealed_pick(edited: &str) -> IncrementalUpdate {
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("sealed.loko", SEALED_PICK);
    let first = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    assert!(first.artifacts.diagnostics.is_empty());
    let update = session
        .edit_and_compile(id, edited, RuntimeMode::CompileOnly)
        .expect("source exists");
    assert!(!update.artifacts.has_errors());
    update
}

#[test]
fn editing_a_sealed_class_retypes_what_relied_on_its_subclasses() {
    let class = |artifacts: &SessionArtifacts, name: &str| {
        artifacts
            .sem
            .classes
            .iter()
            .find(|class| class.name == name)
            .expect("class")
            .definition
    };
    let report = |update: &IncrementalUpdate, artifact| {
        cache_report(update, artifact)
            .map(|report| (report.affected, report.action))
            .expect("a report")
    };
    let dispatch = |artifacts: &SessionArtifacts| {
        artifacts
            .typing
            .definition(function_definition(artifacts, "main"))
            .expect("main")
            .decisions[0]
            .verdict
    };

    // `main`'s typing reads `<shape>`'s cone, which covers every
    // subclass and its sealing.
    let first =
        CompilerSession::compile_source("sealed.loko", SEALED_PICK, RuntimeMode::CompileOnly);
    let shape = class(&first, "<shape>");
    let graph = first.dump_artifact_graph();
    let edge = format!(
        "{} <- {}",
        artifact_label(QueryArtifact::DefinitionTyping(function_definition(
            &first, "main"
        ))),
        artifact_label(QueryArtifact::ClassCone(shape))
    );
    assert!(graph.contains(&edge), "{graph}");
    assert_eq!(dispatch(&first), typing::TypingVerdict::Proved);

    // A class edit renumbers classes, so it re-checks every definition;
    // a new subclass leaves a piece `area` has no method for.
    let update = edit_sealed_pick(&format!(
        "{SEALED_PICK}\ndefine class <triangle> (<shape>)\nend;"
    ));
    let main = function_definition(&update.artifacts, "main");
    assert_eq!(
        report(&update, QueryArtifact::DefinitionTyping(main)),
        (true, CacheAction::Recomputed)
    );
    assert_eq!(dispatch(&update.artifacts), typing::TypingVerdict::Checked);

    // So does removing one, which leaves the decision proved.
    let update = edit_sealed_pick(
        &SEALED_PICK
            .replace("define sealed class <square> (<shape>)\nend;\n", "")
            .replace("define method area(s :: <square>)\n  4\nend;\n", ""),
    );
    let main = function_definition(&update.artifacts, "main");
    assert_eq!(
        report(&update, QueryArtifact::DefinitionTyping(main)),
        (true, CacheAction::Recomputed)
    );
    assert_eq!(dispatch(&update.artifacts), typing::TypingVerdict::Proved);

    // And unsealing.
    let update = edit_sealed_pick(&SEALED_PICK.replace(
        "define sealed abstract class <shape>",
        "define abstract class <shape>",
    ));
    assert_eq!(dispatch(&update.artifacts), typing::TypingVerdict::Checked);

    // Sealing a generic is local to it, yet reaches every sender that
    // assumes its method set, through the method table.
    let update = edit_sealed_pick(
        &SEALED_PICK.replace("define generic area(x);", "define sealed generic area(x);"),
    );
    let area = update.artifacts.sem.generics[0].definition;
    assert_eq!(
        report(&update, QueryArtifact::MethodTable(area)),
        (true, CacheAction::Recomputed)
    );
    let main = function_definition(&update.artifacts, "main");
    assert!(report(&update, QueryArtifact::DefinitionTyping(main)).0);
    let quiet = function_definition(&update.artifacts, "quiet");
    assert!(!report(&update, QueryArtifact::DefinitionTyping(quiet)).0);
}

#[test]
fn adding_a_method_retypes_every_sender_of_its_generic() {
    let update = edit_pick_shape(&format!(
        "{PICK_SHAPE}\ndefine method area(s :: <square>)\n  4\nend;"
    ));
    let area = update.artifacts.sem.generics[0].definition;
    let affected = |artifact| cache_report(&update, artifact).is_some_and(|r| r.affected);
    assert!(affected(QueryArtifact::MethodTable(area)));
    for sender in ["main", "other"] {
        let sender = function_definition(&update.artifacts, sender);
        assert!(affected(QueryArtifact::DefinitionTyping(sender)));
    }
    for bystander in ["pick", "quiet"] {
        let bystander = function_definition(&update.artifacts, bystander);
        assert!(!affected(QueryArtifact::DefinitionTyping(bystander)));
    }
    let circle_method = update.artifacts.sem.methods[0].definition;
    assert!(!affected(QueryArtifact::MethodLowering(circle_method)));

    // The structured mutation reports the same impact.
    let mut artifacts =
        CompilerSession::compile_source("pick.loko", PICK_SHAPE, RuntimeMode::CompileOnly);
    let outcome = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: generic_id(&artifacts, "area"),
            method_source: "define method area(s :: <square>)\n  4\nend;".into(),
        })
        .expect("mutation should succeed");
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::MethodTable(area))
    );
    for sender in ["main", "other"] {
        let sender = function_definition(&artifacts, sender);
        assert!(
            outcome
                .affected_artifacts
                .contains(&QueryArtifact::DefinitionTyping(sender))
        );
    }
    for bystander in ["pick", "quiet"] {
        let bystander = function_definition(&artifacts, bystander);
        assert!(
            !outcome
                .affected_artifacts
                .contains(&QueryArtifact::DefinitionTyping(bystander))
        );
    }
}

#[test]
fn constant_value_edit_retypes_its_readers() {
    let source = "define constant limit = 3;\n\
                      define function main()\n  limit + 1\nend;\n\
                      define function quiet()\n  1\nend;";
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("limit.loko", source);
    let _ = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    let update = session
        .edit_and_compile(
            id,
            &source.replace("limit = 3", "limit = 4"),
            RuntimeMode::CompileOnly,
        )
        .expect("source exists");
    let limit = update.artifacts.sem.constants[0].definition;
    let main = function_definition(&update.artifacts, "main");
    let quiet = function_definition(&update.artifacts, "quiet");
    let affected = |artifact| cache_report(&update, artifact).is_some_and(|r| r.affected);
    assert!(affected(QueryArtifact::Contract(limit)));
    assert!(affected(QueryArtifact::DefinitionTyping(main)));
    assert!(!affected(QueryArtifact::DefinitionTyping(quiet)));
    assert!(!affected(QueryArtifact::Bind));
}

#[test]
fn slot_default_body_edit_retypes_the_slot_and_lowers_again() {
    // The default's code is typed as the slot, so editing it changes the
    // slot's sem output, retypes the slot and lowers again.
    let source = "define class <box> (<object>)\n  \
                      slot n :: <integer> = begin\n    \
                      let u = 0;\n    while (u < 3) u := u + 1 end;\n    u\n  end;\n\
                      end;\n\
                      define function main() => <integer>\n  make(<box>).n\nend;";
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("box.loko", source);
    let _ = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    let update = session
        .edit_and_compile(
            id,
            &source.replace("u < 3", "u < 4"),
            RuntimeMode::CompileOnly,
        )
        .expect("source exists");
    let slot = update.artifacts.sem.classes[1].direct_slots[0].definition;
    let main = function_definition(&update.artifacts, "main");
    for artifact in [
        QueryArtifact::DefinitionSem(slot),
        QueryArtifact::DefinitionTyping(slot),
        QueryArtifact::LoweredModule,
    ] {
        assert_eq!(
            cache_action(&update, artifact),
            Some(CacheAction::Recomputed),
            "{artifact:?}"
        );
    }
    assert!(update.artifacts.typing.definition(main).is_some());
    assert_eq!(
        update
            .artifacts
            .typing
            .definition(slot)
            .map(|typed| typed.kind),
        Some(DefinitionKind::Slot)
    );
}

#[test]
fn installed_code_runs_its_own_slot_defaults() {
    // The retried `remake` makes a box under the new code, whose default
    // is the edited one.
    let old = "define class <box> (<object>)\n  \
                   slot n :: <integer> = begin let k = 1; k end;\nend;\n\
                   define class <oops> (<error>)\nend;\n\
                   define function remake() => <integer>\n  \
                   let b = make(<box>);\n  signal(make(<oops>));\n  b.n\nend;\n\
                   define function main() => <integer>\n  remake()\nend;";
    let new = old
        .replace("let k = 1; k", "let k = 7; k")
        .replace("\n  signal(make(<oops>));", "");
    let seen = run_across_an_edit(old, &new, Then::Retry("remake"));
    assert_eq!((seen.refused, seen.retry_refused), (None, None));
    assert_eq!(seen.value, Some(FunctionValue::Integer(7)));
}

#[test]
fn constant_body_edit_retypes_its_readers() {
    // The constant's type comes from a loop over its own locals, so
    // its contract fingerprint must read them to see the edit.
    let source = "define constant $f = begin\n  let u = 0;\n  \
                      while (u < 3) u := u + 1 end;\n  u\nend;\n\
                      define function main() => <integer>\n  \
                      let x :: limited(<integer>, min: 3) = $f;\n  x\nend;";
    let mut session = IncrementalCompilerSession::new();
    let id = session.add_source("loop.loko", source);
    let _ = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");
    let update = session
        .edit_and_compile(
            id,
            &source.replace("u < 3", "u < 1"),
            RuntimeMode::CompileOnly,
        )
        .expect("source exists");
    let constant = update.artifacts.sem.constants[0].definition;
    let main = function_definition(&update.artifacts, "main");
    let affected = |artifact| cache_report(&update, artifact).is_some_and(|r| r.affected);
    assert!(affected(QueryArtifact::Contract(constant)));
    assert!(affected(QueryArtifact::DefinitionTyping(main)));
}

#[test]
fn closure_body_edit_changes_its_enclosing_definition() {
    let before = CompilerSession::compile_source(
        "closure.loko",
        "define function main()\n  \
             let f = method (x :: <integer>) => <integer> x + 1 end;\n  (f)(2)\nend;",
        RuntimeMode::CompileOnly,
    );
    let after = CompilerSession::compile_source(
        "closure.loko",
        "define function main()\n  \
             let f = method (x :: <integer>) => <integer> x + 2 end;\n  (f)(2)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert!(!before.has_errors());
    let main = function_definition(&after, "main");
    let diff = CompilerSession::diff(&before, &after);
    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].definition.id, main);
    assert!(
        diff.affected
            .iter()
            .any(|report| report.artifact == QueryArtifact::DefinitionTyping(main))
    );
}

#[test]
fn session_inputs_reach_only_their_dependents() {
    let mut session = IncrementalCompilerSession::new();
    assert_eq!(session.codegen_policy(), lower::CodegenPolicy::Proved);
    let id = session.add_source("pick.loko", PICK_SHAPE);
    let _ = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added");

    // A typing configuration change re-derives diagnostics only.
    session.set_typing_config(typing::TypingConfig::strict());
    let retyped = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source exists");
    for untouched in [
        QueryArtifact::LoweredModule,
        QueryArtifact::TapeProgram,
        QueryArtifact::CodegenPolicy,
    ] {
        let report = cache_report(&retyped, untouched).expect("artifact report");
        assert!(!report.affected, "{untouched:?}");
        assert_eq!(report.action, CacheAction::Reused, "{untouched:?}");
    }

    // A codegen policy change lowers again, from the recorded typing.
    session.set_codegen_policy(lower::CodegenPolicy::Off);
    let policy = session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source exists");
    assert_eq!(policy.artifacts.codegen_policy(), lower::CodegenPolicy::Off);
    assert!(policy.dependency_edges().iter().any(|edge| {
        edge.dependent == QueryArtifact::LoweredModule
            && edge.dependency == QueryArtifact::CodegenPolicy
    }));
    let report = cache_report(&policy, QueryArtifact::CodegenPolicy).expect("policy report");
    assert!(report.affected && report.invalidated);
    assert_eq!(report.action, CacheAction::Recomputed);
    for lowered in [QueryArtifact::LoweredModule, QueryArtifact::TapeProgram] {
        let report = cache_report(&policy, lowered).expect("lowering report");
        assert!(report.affected, "{lowered:?}");
    }
    for untouched in [QueryArtifact::Typing, QueryArtifact::Bind] {
        let report = cache_report(&policy, untouched).expect("artifact report");
        assert!(!report.affected, "{untouched:?}");
        assert_eq!(report.action, CacheAction::Reused, "{untouched:?}");
    }
    assert_eq!(
        policy.artifacts.typing.config,
        typing::TypingConfig::strict()
    );
}

/// `main` adds two small integers, whose sum typing proves fits.
const SMALL_SUM: &str = "define function main() => <integer>\n  \
        let x :: <integer> = 3;\n  x + 4\nend;";

#[test]
fn a_codegen_policy_change_lowers_and_runs_the_new_code() {
    let mut session = IncrementalCompilerSession::new();
    session.set_codegen_policy(lower::CodegenPolicy::Off);
    let id = session.add_source("sum.loko", SMALL_SUM);
    let off = session
        .compile(id, RuntimeMode::RunMain)
        .expect("source was just added");
    assert!(
        off.artifacts
            .dump_stage(DumpStage::Lowered)
            .contains("i64.add_ovf")
    );

    session.set_codegen_policy(lower::CodegenPolicy::Proved);
    let proved = session
        .compile(id, RuntimeMode::RunMain)
        .expect("source exists");
    let lowered = proved.artifacts.dump_stage(DumpStage::Lowered);
    assert!(!lowered.contains("i64.add_ovf"), "{lowered}");
    assert!(lowered.contains("i64.add "), "{lowered}");
    for recomputed in [QueryArtifact::LoweredModule, QueryArtifact::TapeProgram] {
        let report = cache_report(&proved, recomputed).expect("artifact report");
        assert!(report.affected, "{recomputed:?}");
        assert_eq!(report.action, CacheAction::Recomputed, "{recomputed:?}");
    }
    // The new tape runs again, to the same value.
    let run = cache_report(&proved, QueryArtifact::RuntimeResult).expect("run report");
    assert!(run.affected);
    assert_eq!(run.action, CacheAction::Reused);
    let typing = cache_report(&proved, QueryArtifact::Typing).expect("typing report");
    assert_eq!(typing.action, CacheAction::Reused);
    assert_eq!(
        proved
            .artifacts
            .runtime_result
            .as_ref()
            .map(ToString::to_string),
        off.artifacts
            .runtime_result
            .as_ref()
            .map(ToString::to_string)
    );
    let main = function_definition(&proved.artifacts, "main");
    let decision = proved
        .artifacts
        .typing
        .decisions()
        .find(|decision| decision.owner == main)
        .expect("the sum is a check site");
    assert_eq!(
        proved.artifacts.check_codegen(decision),
        CheckCodegen::Specialized
    );
    assert_eq!(off.artifacts.check_codegen(decision), CheckCodegen::Kept);
}

#[test]
fn typing_objects_name_the_codegen_policy_and_what_it_relies_on() {
    let explain = |policy: lower::CodegenPolicy| {
        let mut session = CompilerSession::new();
        session.set_codegen_policy(policy);
        let id = session.add_source("sum.loko", SMALL_SUM);
        let artifacts = session
            .compile(id, RuntimeMode::CompileOnly)
            .expect("source was just added");
        let objects = artifacts.environment_objects();
        let config = eop_object(&objects, TYPING_CONFIG_OBJECT_ID);
        let main = function_definition(&artifacts, "main");
        let decision = artifacts
            .typing
            .decisions()
            .find(|decision| decision.owner == main)
            .expect("the sum is a check site");
        (
            config.inspection.detail.clone(),
            artifacts
                .explain_typing(&typing_decision_object_id(decision))
                .expect("decision explanation"),
        )
    };

    let (inspection, decision) = explain(lower::CodegenPolicy::Off);
    assert!(
        inspection.starts_with("config=soft codegen=off "),
        "{inspection}"
    );
    assert!(
        decision.contains("codegen: kept (policy off)\n"),
        "{decision}"
    );
    assert!(
        decision.contains("contract: advisory; the runtime still performs this check\n"),
        "{decision}"
    );

    let (inspection, decision) = explain(lower::CodegenPolicy::Proved);
    assert!(
        inspection.starts_with("config=soft codegen=proved "),
        "{inspection}"
    );
    assert!(
        decision.contains("codegen: specialized (policy proved)\n"),
        "{decision}"
    );
    assert!(
        decision.contains("contract: relied on; the generated code acts on this decision"),
        "{decision}"
    );
}

#[test]
fn incremental_definition_edit_marks_broad_dependents_affected() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                      define function main()\n  area(make(<circle>, radius: 10))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                     define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                     define function main()\n  area(make(<circle>, radius: 10))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", before);
    let _ = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");

    assert!(update.invalidated_count() > 0);
    assert!(cache_report(&update, QueryArtifact::Bind).is_some_and(|report| report.affected));
    assert!(
        cache_report(&update, QueryArtifact::LoweredModule).is_some_and(|report| report.affected)
    );
    assert!(
        cache_report(&update, QueryArtifact::TapeProgram).is_some_and(|report| report.affected)
    );
}

#[test]
fn incremental_class_reference_edit_recomputes_only_dependent_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                      define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                      define function main()\n  let klass = <circle>;\n  area(make(klass, radius: 10))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                     define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                     define function main()\n  let klass = <square>;\n  area(make(klass, side: 9))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let circle = first.artifacts.sem.methods[0].definition;
    let square = first.artifacts.sem.methods[1].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Function
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(circle)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(circle)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("class-object c2")
    );
}

#[test]
fn incremental_callable_target_edit_recomputes_only_function_artifacts() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                      define function inc(x)\n  x + 1\nend;\n\
                      define function dec(x)\n  x - 1\nend;\n\
                      define function main()\n  let f = inc;\n  (f)(10) + area(make(<circle>, radius: 2))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                     define function inc(x)\n  x + 1\nend;\n\
                     define function dec(x)\n  x - 1\nend;\n\
                     define function main()\n  let f = dec;\n  (f)(10) + area(make(<circle>, radius: 2))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("callable.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let method = first.artifacts.sem.methods[0].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Function
            && change.definition.name == "main"
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(method)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(method)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("known-callable function f1")
    );
}

#[test]
fn incremental_callee_signature_edit_retypes_an_anonymous_method_passed_to_it() {
    // `x` takes the range of `each`'s callable parameter, which proves
    // the conversion; widening that parameter changes what the method
    // in `main` takes, so `main` changes and its conversion is checked.
    let before = "define function each(f :: callable(limited(<integer>, min: 0, max: 9)) => ())\n \
                      => ()\n  f(7)\nend;\n\
                      define function main() => <integer>\n  \
                      each(method (x) as(<u32>, x) end);\n  0\nend;";
    let after = before.replace("limited(<integer>, min: 0, max: 9)", "<integer>");
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("each.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    assert!(
        first
            .artifacts
            .dump_stage(DumpStage::Typing)
            .contains("s0 range proved rule=range-within")
    );

    let update = session
        .edit_and_compile(file, &after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");
    assert!(diff.changed.iter().any(|change| {
        change.definition.name == "main" && change.change == DefinitionChangeKind::Modified
    }));
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Typing)
            .contains("s0 range checked rule=range-overlaps")
    );
}

#[test]
fn incremental_function_signature_edit_recomputes_callers_without_method_recompute() {
    let before = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                      define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                      define generic area(x);\n\
                      define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                      define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                      define function hold(x :: <integer>)\n  x\nend;\n\
                      define function main()\n  let ignored = hold(7);\n  area(make(<circle>, radius: 10))\nend;";
    let after = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
                     define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
                     define generic area(x);\n\
                     define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
                     define method area(s :: <square>)\n  s.side * s.side\nend;\n\
                     define function hold(x :: <object>) => <object>\n  x\nend;\n\
                     define function main()\n  let ignored = hold(7);\n  area(make(<circle>, radius: 10))\nend;";
    let mut session = IncrementalCompilerSession::new();
    let file = session.add_source("area.loko", before);
    let first = session
        .compile(file, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let circle = first.artifacts.sem.methods[0].definition;
    let square = first.artifacts.sem.methods[1].definition;

    let update = session
        .edit_and_compile(file, after, RuntimeMode::CompileOnly)
        .expect("source should exist");
    let diff = update.diff.as_ref().expect("edit should produce a diff");

    assert!(diff.changed.iter().any(|change| {
        change.definition.kind == DefinitionKind::Function
            && change.definition.name == "hold"
            && change.change == DefinitionChangeKind::Modified
    }));
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(circle)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(circle)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodLowering(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::MethodTape(square)),
        Some(CacheAction::Reused)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::LoweredModule),
        Some(CacheAction::Recomputed)
    );
    assert_eq!(
        cache_action(&update, QueryArtifact::TapeProgram),
        Some(CacheAction::Recomputed)
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Sem)
            .contains("hold(x:object-top) result=object-top return=object-top")
    );
    assert!(
        update
            .artifacts
            .dump_stage(DumpStage::Lowered)
            .contains("box.any")
    );
}

fn cache_action(update: &IncrementalUpdate, artifact: QueryArtifact) -> Option<CacheAction> {
    cache_report(update, artifact).map(|report| report.action)
}

fn cache_report(
    update: &IncrementalUpdate,
    artifact: QueryArtifact,
) -> Option<&CacheArtifactReport> {
    update
        .reports
        .iter()
        .find(|report| report.artifact == artifact)
}

const MUTATION_FIXTURE: &str = "\
define class <circle> (<object>)
  slot radius :: <integer>;
end;

define class <square> (<object>)
  slot side :: <integer>;
end;

define class <triangle> (<object>)
  slot base :: <integer>;
end;

define generic area(x);

define method area(c :: <circle>)
  c.radius * c.radius
end;

define function score_circle()
  area(make(<circle>, radius: 10))
end;

define function score_square()
  area(make(<square>, side: 7))
end;

define function score_triangle()
  area(make(<triangle>, base: 9))
end;

define function unrelated_constant()
  4242
end;
";

const MUTATION_TRIANGLE_METHOD: &str = "\
define method area(t :: <triangle>)
  t.base * t.base
end;
";

const MUTATION_SQUARE_METHOD: &str = "\
define method area(s :: <square>)
  s.side * s.side
end;
";

fn mutation_fixture() -> SessionArtifacts {
    CompilerSession::compile_source(
        "mutation_fixture.loko",
        MUTATION_FIXTURE,
        RuntimeMode::CompileOnly,
    )
}

fn generic_id(artifacts: &SessionArtifacts, name: &str) -> sem::GenericFunctionId {
    artifacts
        .sem
        .generics
        .iter()
        .find(|generic| generic.name == name)
        .map(|generic| generic.id)
        .expect("generic should exist")
}

fn artifact_keys(artifacts: &SessionArtifacts) -> Vec<ArtifactKey> {
    artifacts
        .artifact_reports()
        .into_iter()
        .map(|report| report.key)
        .collect()
}

#[test]
fn apply_add_method_inserts_method_and_routes_dispatch_to_it() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    let circle_method_count_before = artifacts
        .sem
        .methods
        .iter()
        .filter(|method| method.generic == area)
        .count();
    assert_eq!(circle_method_count_before, 1);

    let circle_result = run_scalar(&artifacts, "score_circle");
    assert!(matches!(circle_result, Ok(FunctionValue::Integer(100))));

    let outcome = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("mutation should succeed");

    assert_eq!(outcome.mutation_id, 0);
    assert_eq!(
        outcome.recompute_strategy,
        RecomputeStrategy::FullCandidateRebuild
    );
    assert!(!outcome.affected_artifacts.is_empty());

    let inserted = &artifacts.sem.methods[outcome.inserted_method().unwrap().0 as usize];
    assert_eq!(inserted.generic, area);
    assert!(matches!(
        inserted.origin,
        sem::MethodOrigin::Session { sequence: 0 }
    ));

    assert_eq!(
        artifacts
            .sem
            .methods
            .iter()
            .filter(|method| method.generic == area)
            .count(),
        2
    );

    let circle_after = run_scalar(&artifacts, "score_circle");
    assert!(matches!(circle_after, Ok(FunctionValue::Integer(100))));
    let square_after = run_scalar(&artifacts, "score_square");
    assert!(matches!(square_after, Ok(FunctionValue::Integer(49))));

    assert_eq!(artifacts.mutations().len(), 1);
}

#[test]
fn numeric_generics_are_sealed_over_real() {
    let mut artifacts = CompilerSession::compile_source(
        "sealed.loko",
        "define class <point> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define function bump(x :: <object>) => <object>\n  x + 1\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let plus = artifacts
        .sem
        .generics
        .iter()
        .find(|generic| generic.name == "+")
        .expect("`+` generic is created by the dispatching operator");
    let (plus_id, origin) = (plus.id, plus.origin);
    let class = |name: &str| {
        artifacts
            .sem
            .classes
            .iter()
            .find(|class| class.name == name)
            .map(|class| class.id)
    };
    let (integer, float, point) = (
        class("<integer>"),
        class("<double-float>"),
        class("<point>"),
    );
    assert!(!origin.admits_method(&artifacts.sem, &[integer, integer]));
    assert!(!origin.admits_method(&artifacts.sem, &[float, integer]));
    assert!(origin.admits_method(&artifacts.sem, &[point, integer]));

    let result = artifacts.apply_mutation(SessionMutation::AddMethod {
        generic: plus_id,
        method_source: "define method plus(x :: <integer>, y :: <integer>)\n  0\nend;".into(),
    });
    assert!(matches!(
        result,
        Err(MutationError::SealedGeneric { generic }) if generic == plus_id
    ));
    assert_eq!(artifacts.mutations().len(), 0);
}

#[test]
fn a_sealed_generic_takes_no_method_from_a_session_mutation() {
    let source =
        MUTATION_FIXTURE.replace("define generic area(x);", "define sealed generic area(x);");
    let mut artifacts =
        CompilerSession::compile_source("sealed_area.loko", &source, RuntimeMode::CompileOnly);
    assert!(!artifacts.has_errors());
    let area = generic_id(&artifacts, "area");
    let generic = artifacts
        .environment_objects()
        .into_iter()
        .find(|object| object.id.as_str() == format!("generic:g{}", area.0))
        .expect("generic object");
    assert!(
        !generic
            .affordances
            .contains(EnvironmentAffordance::AddMethod),
        "a sealed generic offers no add-method"
    );
    assert!(generic.inspection.detail.ends_with(" sealing=sealed"));

    let result = artifacts.apply_mutation(SessionMutation::AddMethod {
        generic: area,
        method_source: "define method area(s :: <square>)\n  s.side * s.side\nend;".into(),
    });
    assert!(matches!(
        result,
        Err(MutationError::SealedGeneric { generic }) if generic == area
    ));
    assert_eq!(artifacts.mutations().len(), 0);
}

#[test]
fn sealing_a_generic_that_session_mutations_extended_fails_their_replay() {
    let artifacts = fixture_with_two_session_mutations();
    let sealed = artifacts
        .pristine_source
        .replace("define generic area(x);", "define sealed generic area(x);");
    let outcome = artifacts.replay_against(&build_source_file(&sealed));
    let failure = outcome.failed.expect("the first add-method is refused");
    assert_eq!(failure.log_index, 0);
    assert!(matches!(
        failure.cause,
        MutationError::SealedGeneric { generic } if generic == generic_id(&artifacts, "area")
    ));
    assert!(outcome.applied.is_empty());
}

#[test]
fn an_abstract_class_has_no_direct_instances() {
    let source = "define abstract class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 1;\nend;\n\
             define function direct() => <shape>\n  make(<shape>)\nend;";
    let artifacts =
        CompilerSession::compile_source("abstract.loko", source, RuntimeMode::CompileOnly);
    let codes = artifacts
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect::<Vec<_>>();
    assert_eq!(codes, [DiagnosticCode::AbstractClassMake]);

    // A class value may name a subclass, so `make` on one bounded by an
    // abstract class compiles, and only concrete classes are candidates:
    // a value naming the abstract class itself traps.
    let source = "define abstract class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 1;\nend;\n\
             define function build(c :: class <shape>) => <shape>\n  make(c)\nend;\n\
             define function circle() => <integer>\n  as(<circle>, build(<circle>)).radius\nend;\n\
             define function shape() => <integer>\n  as(<circle>, build(<shape>)).radius\nend;";
    let artifacts =
        CompilerSession::compile_source("abstract.loko", source, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let candidates = artifacts
        .sem
        .functions
        .iter()
        .find(|function| function.name == "build")
        .and_then(|function| match &function.body.result {
            sem::Expr::MakeRuntimeClass { candidates, .. } => Some(
                candidates
                    .iter()
                    .map(|candidate| {
                        artifacts.sem.classes[candidate.class.0 as usize]
                            .name
                            .clone()
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        });
    assert_eq!(candidates, Some(vec!["<circle>".to_string()]));
    assert!(matches!(
        run_scalar(&artifacts, "circle"),
        Ok(FunctionValue::Integer(1))
    ));
    assert!(run_scalar(&artifacts, "shape").is_err());
}

#[test]
fn sealing_reaches_the_runtime_layout_and_its_hierarchy() {
    use interloko_model::types::ClassHierarchy;

    let source = "define sealed abstract class <shape> (<object>)\nend;\n\
             define sealed class <circle> (<shape>)\nend;\n\
             define class <square> (<shape>)\nend;\n\
             define sealed generic area(s :: <shape>);";
    let artifacts =
        CompilerSession::compile_source("sealed.loko", source, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let sem = &artifacts.sem;
    let layout = &artifacts.code_unit().expect("tape").layout;
    let class = |name: &str| layout.class_id(name).expect("class");
    let (shape, circle, square) = (class("<shape>"), class("<circle>"), class("<square>"));
    for hierarchy in [sem as &dyn ClassHierarchy, layout as &dyn ClassHierarchy] {
        assert_eq!(
            hierarchy.sealed_subclasses(shape),
            Some(vec![circle, square])
        );
        assert_eq!(hierarchy.sealed_subclasses(circle), Some(Vec::new()));
        assert_eq!(hierarchy.sealed_subclasses(square), None);
        assert!(hierarchy.is_abstract(shape));
        assert!(!hierarchy.is_abstract(circle));
        // A sealed concrete class with no subclasses is closed.
        assert!(hierarchy.is_closed(circle));
        assert!(!hierarchy.is_closed(shape));
        assert!(!hierarchy.is_closed(square));
    }
    assert_eq!(
        layout
            .generic(sem.generics[0].id)
            .map(|generic| generic.sealing),
        Some(Sealing::Sealed)
    );
}

#[test]
fn apply_add_method_rejects_extra_class_definition() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    // The mutation source defines a fresh class alongside the method.
    // <pentagon> is not in the fixture, so this is a genuine class
    // addition the affordance must reject.
    let extra_class_and_method = "\
define class <pentagon> (<object>)
  slot edges :: <integer>;
end;

define method area(p :: <pentagon>)
  p.edges
end;
";

    let result = artifacts.apply_mutation(SessionMutation::AddMethod {
        generic: area,
        method_source: extra_class_and_method.into(),
    });

    // Class mutations are out of scope for this slice; the candidate AST
    // gained two definitions, so the structural-delta guard rejects.
    assert!(matches!(result, Err(MutationError::NotAMethodDefinition)));
    assert_eq!(artifacts.mutations().len(), 0);
    assert!(
        !artifacts
            .sem
            .classes
            .iter()
            .any(|class| class.name == "<pentagon>"),
        "rejected class addition must not leak into the live session"
    );
}

#[test]
fn apply_add_method_preserves_session_origin_across_multiple_mutations() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    let first = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    assert_eq!(first.mutation_id, 0);

    let second = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    assert_eq!(second.mutation_id, 1);
    assert_eq!(artifacts.mutations().len(), 2);

    // Both inserted methods keep their MethodOrigin::Session marker
    // after the second candidate-and-swap rebuild. Without the
    // re-tagging fix, the first method would silently revert to
    // MethodOrigin::Source because the recompile parses its appended
    // source as ordinary input.
    let square = &artifacts.sem.methods[first.inserted_method().unwrap().0 as usize];
    assert!(
        matches!(square.origin, sem::MethodOrigin::Session { sequence: 0 }),
        "first session method should retain sequence 0, got {:?}",
        square.origin
    );
    let triangle = &artifacts.sem.methods[second.inserted_method().unwrap().0 as usize];
    assert!(
        matches!(triangle.origin, sem::MethodOrigin::Session { sequence: 1 }),
        "second session method should carry sequence 1, got {:?}",
        triangle.origin
    );

    // Source-origin method survives both rebuilds unchanged.
    let circle_method = artifacts
        .sem
        .methods
        .iter()
        .find(|method| method.generic == area && matches!(method.origin, sem::MethodOrigin::Source))
        .expect("source-origin circle method should still exist");
    assert!(matches!(circle_method.origin, sem::MethodOrigin::Source));

    // All three dispatch paths work after the two mutations.
    let circle_result = run_scalar(&artifacts, "score_circle");
    assert!(matches!(circle_result, Ok(FunctionValue::Integer(100))));
    let square_result = run_scalar(&artifacts, "score_square");
    assert!(matches!(square_result, Ok(FunctionValue::Integer(49))));
    let triangle_result = run_scalar(&artifacts, "score_triangle");
    assert!(matches!(triangle_result, Ok(FunctionValue::Integer(81))));
}

#[test]
fn apply_mutation_records_one_log_entry_per_successful_mutation() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    assert!(artifacts.mutations().is_empty());

    let first_outcome = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    assert_eq!(artifacts.mutations().len(), 1);
    let first_entry = &artifacts.mutations()[0];
    assert_eq!(first_entry.mutation_id, 0);
    assert_eq!(first_entry.outcome.mutation_id, first_outcome.mutation_id);
    assert_eq!(
        first_entry.outcome.inserted_method(),
        first_outcome.inserted_method()
    );
    match &first_entry.request {
        SessionMutation::AddMethod {
            generic: g,
            method_source: src,
        } => {
            assert_eq!(*g, area);
            assert!(src.contains("<square>"));
        }
        other => panic!("expected an add-method request, got {other:?}"),
    }

    let second_outcome = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    assert_eq!(artifacts.mutations().len(), 2);
    let entries = artifacts.mutations();
    assert_eq!(entries[1].mutation_id, 1);
    assert_eq!(entries[1].outcome.mutation_id, second_outcome.mutation_id);
    assert_eq!(
        entries[1].outcome.inserted_method(),
        second_outcome.inserted_method()
    );
    // The first entry survives unchanged across the second
    // candidate-and-swap rebuild.
    assert_eq!(entries[0].mutation_id, 0);
    assert_eq!(
        entries[0].outcome.inserted_method(),
        first_outcome.inserted_method()
    );
}

#[test]
fn apply_mutation_failed_attempt_does_not_append_to_log() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    let first = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    assert_eq!(artifacts.mutations().len(), 1);

    // Garbage source: should be rejected as a parse failure and must
    // not leave a log entry behind.
    let err = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: "define method !!! garbage".into(),
        })
        .expect_err("garbage source should be rejected");
    assert!(matches!(err, MutationError::ParseFailed { .. }));
    assert_eq!(artifacts.mutations().len(), 1);
    assert_eq!(artifacts.mutations()[0].mutation_id, first.mutation_id);

    // Duplicate-specializer: also a rejection mode; same invariant.
    let err = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: "define method area(s :: <square>)\n  s.side\nend;".into(),
        })
        .expect_err("duplicate specializer should be rejected");
    assert!(matches!(err, MutationError::DuplicateSpecializer { .. }));
    assert_eq!(artifacts.mutations().len(), 1);
}

#[test]
fn mutation_log_drives_provenance_after_external_origin_tampering() {
    // The log is the source of truth for MethodOrigin::Session. Even if
    // a caller hand-edits the origin field between mutations, the next
    // candidate-and-swap rebuild restores it from the log entry.
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    let first = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    artifacts.sem.methods[first.inserted_method().unwrap().0 as usize].origin =
        sem::MethodOrigin::Source;

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");

    let square = &artifacts.sem.methods[first.inserted_method().unwrap().0 as usize];
    assert!(
        matches!(square.origin, sem::MethodOrigin::Session { sequence: 0 }),
        "log-driven retag should restore the tampered origin; got {:?}",
        square.origin
    );
}

#[test]
fn mutation_log_projects_one_eop_record_per_entry() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    // No mutations yet: no mutation:m* objects exist.
    let initial_objects = artifacts.environment_objects();
    assert!(
        !initial_objects
            .iter()
            .any(|object| object.id.as_str().starts_with("mutation:")),
        "no mutation EOP records should exist before any mutation is applied"
    );

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");

    let after_first = artifacts.environment_objects();
    let first = eop_object(&after_first, "mutation:m0");
    assert_eq!(first.kind, EnvironmentKind::Mutation);
    assert_eq!(first.origin, EnvironmentOrigin::Session);
    assert_eq!(first.storage, EnvironmentStorage::TransientInMemory);
    assert_eq!(first.meta_class, "<mutation>");
    let inspection = first.inspection.detail.as_str();
    assert!(inspection.contains("mutation-id=0"));
    assert!(inspection.contains("request=add-method"));
    assert!(inspection.contains("strategy=full-candidate-rebuild"));
    // The slice deliberately reports the strategy honestly; nothing in
    // the EOP surface should claim cache reuse yet.
    assert!(!inspection.contains("reused"));

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");

    let after_second = artifacts.environment_objects();
    let mutation_count = after_second
        .iter()
        .filter(|object| object.id.as_str().starts_with("mutation:"))
        .count();
    assert_eq!(mutation_count, 2);
    let second = eop_object(&after_second, "mutation:m1");
    assert_eq!(second.kind, EnvironmentKind::Mutation);
    assert!(second.inspection.detail.as_str().contains("mutation-id=1"));
}

#[test]
fn rewind_to_first_id_keeps_first_and_drops_second_mutation() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    let first = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    assert_eq!(artifacts.mutations().len(), 2);

    let outcome = artifacts
        .rewind_to(Some(first.mutation_id))
        .expect("rewind should succeed");
    assert_eq!(outcome.retained_count, 1);
    assert_eq!(outcome.dropped.len(), 1);
    assert_eq!(outcome.dropped[0].mutation_id, 1);
    assert_eq!(
        outcome.recompute_strategy,
        RecomputeStrategy::FullCandidateRebuild
    );

    // The first session method survives with its provenance intact.
    assert_eq!(artifacts.mutations().len(), 1);
    let square = &artifacts.sem.methods[first.inserted_method().unwrap().0 as usize];
    assert!(matches!(
        square.origin,
        sem::MethodOrigin::Session { sequence: 0 }
    ));

    // Dispatch through the surviving square method still works; the
    // triangle path is gone, so score_triangle no longer finds an
    // applicable method and signals `<no-applicable-method>`.
    let square_result = run_scalar(&artifacts, "score_square");
    assert!(matches!(square_result, Ok(FunctionValue::Integer(49))));
    let circle_result = run_scalar(&artifacts, "score_circle");
    assert!(matches!(circle_result, Ok(FunctionValue::Integer(100))));
    let triangle_result = run_scalar(&artifacts, "score_triangle");
    assert!(matches!(
        triangle_result,
        Err(FunctionCallError::UnhandledCondition {
            no_applicable_method: Some(_),
            ..
        })
    ));
}

#[test]
fn rewind_to_pristine_drops_all_mutations() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");

    let outcome = artifacts
        .rewind_to(None)
        .expect("rewind to pristine should succeed");
    assert_eq!(outcome.retained_count, 0);
    assert_eq!(outcome.dropped.len(), 2);

    assert!(artifacts.mutations().is_empty());
    // No session-origin methods remain on the area generic; the only
    // method on area is the pristine source method (circle).
    let area_methods: Vec<_> = artifacts
        .sem
        .methods
        .iter()
        .filter(|method| method.generic == area)
        .collect();
    assert_eq!(area_methods.len(), 1);
    assert!(matches!(area_methods[0].origin, sem::MethodOrigin::Source));

    let circle_result = run_scalar(&artifacts, "score_circle");
    assert!(matches!(circle_result, Ok(FunctionValue::Integer(100))));
    let square_result = run_scalar(&artifacts, "score_square");
    assert!(matches!(
        square_result,
        Err(FunctionCallError::UnhandledCondition {
            no_applicable_method: Some(_),
            ..
        })
    ));
}

#[test]
fn rewind_to_out_of_range_target_returns_error_and_preserves_state() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    let before_log = artifacts.mutations().to_vec();
    let before_methods = artifacts.sem.methods.clone();
    let before_artifact_keys = artifact_keys(&artifacts);

    let err = artifacts
        .rewind_to(Some(99))
        .expect_err("out-of-range target should be rejected");
    match err {
        RewindError::TargetOutOfRange {
            target,
            current_count,
        } => {
            assert_eq!(target, 99);
            assert_eq!(current_count, 1);
        }
        other => panic!("unexpected rewind error: {other:?}"),
    }

    // Live session is byte-for-byte unchanged.
    assert_eq!(artifacts.mutations(), &before_log[..]);
    assert_eq!(artifacts.sem.methods, before_methods);
    assert_eq!(artifact_keys(&artifacts), before_artifact_keys);
}

#[test]
fn rewind_does_not_reuse_mutation_ids_for_subsequent_apply() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    let first = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    let dropped = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    artifacts
        .rewind_to(Some(first.mutation_id))
        .expect("rewind should succeed");

    // Stable session event ids: the dropped id (1) is permanently
    // retired. The next apply gets id 2, not the recycled id 1.
    let next = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("post-rewind mutation should succeed");
    assert_ne!(
        next.mutation_id, dropped.mutation_id,
        "the dropped mutation id must not be reused"
    );
    assert_eq!(next.mutation_id, 2);

    // The current log carries [id 0, id 2] with a deliberate gap where
    // the dropped id 1 used to be.
    let log_ids: Vec<u32> = artifacts
        .mutations()
        .iter()
        .map(|entry| entry.mutation_id)
        .collect();
    assert_eq!(log_ids, Vec::from([0, 2]));

    // Provenance reflects the stable ids: the retained square method
    // still carries Session { 0 } and the new triangle method carries
    // Session { 2 }, not Session { 1 }.
    let square = &artifacts.sem.methods[first.inserted_method().unwrap().0 as usize];
    assert!(matches!(
        square.origin,
        sem::MethodOrigin::Session { sequence: 0 }
    ));
    let triangle = &artifacts.sem.methods[next.inserted_method().unwrap().0 as usize];
    assert!(matches!(
        triangle.origin,
        sem::MethodOrigin::Session { sequence: 2 }
    ));
}

#[test]
fn rewind_to_dropped_id_returns_target_out_of_range() {
    // A dropped id is permanently retired; rewinding to it after the
    // drop must surface TargetOutOfRange rather than silently treating
    // the absent id as "rewind everything <= id".
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    let first = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    let second = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    artifacts
        .rewind_to(Some(first.mutation_id))
        .expect("rewind should succeed");

    // id `second.mutation_id` was dropped by the rewind above. The
    // next rewind_to that target must fail.
    let err = artifacts
        .rewind_to(Some(second.mutation_id))
        .expect_err("rewinding to a dropped id should fail");
    assert!(
        matches!(err, RewindError::TargetOutOfRange { target, .. } if target == second.mutation_id)
    );
    // State unchanged after the failed rewind.
    assert_eq!(artifacts.mutations().len(), 1);
    assert_eq!(artifacts.mutations()[0].mutation_id, first.mutation_id);
}

#[test]
fn rewind_shrinks_mutation_log_eop_records() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    assert_eq!(
        artifacts
            .environment_objects()
            .iter()
            .filter(|object| object.id.as_str().starts_with("mutation:"))
            .count(),
        2
    );

    artifacts.rewind_to(Some(0)).expect("rewind should succeed");

    let after_objects = artifacts.environment_objects();
    let mutation_ids: Vec<_> = after_objects
        .iter()
        .filter_map(|object| {
            let id = object.id.as_str();
            id.starts_with("mutation:").then(|| id.to_string())
        })
        .collect();
    assert_eq!(mutation_ids, Vec::from(["mutation:m0".to_string()]));
}

fn build_source_file(text: &str) -> SourceFile {
    SourceFile::named("mutation_fixture.loko", text)
}

fn fixture_with_two_session_mutations() -> SessionArtifacts {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    artifacts
}

#[test]
fn replay_against_pristine_base_reproduces_full_log_and_dispatch() {
    let artifacts = fixture_with_two_session_mutations();
    let pristine = build_source_file(&artifacts.pristine_source);
    let snapshot_log = artifacts.mutations().to_vec();
    let snapshot_sem_methods = artifacts.sem.methods.clone();

    let outcome = artifacts.replay_against(&pristine);

    assert!(
        outcome.failed.is_none(),
        "replay against pristine should succeed: {:?}",
        outcome.failed
    );
    assert_eq!(outcome.applied.len(), 2);
    assert_eq!(outcome.applied[0].mutation_id, 0);
    assert_eq!(outcome.applied[1].mutation_id, 1);

    // Original session is unchanged.
    assert_eq!(artifacts.mutations(), snapshot_log.as_slice());
    assert_eq!(artifacts.sem.methods, snapshot_sem_methods);

    // Ephemeral artifacts reproduce dispatch behavior.
    let square = run_scalar(&outcome.artifacts, "score_square");
    assert!(matches!(square, Ok(FunctionValue::Integer(49))));
    let triangle = run_scalar(&outcome.artifacts, "score_triangle");
    assert!(matches!(triangle, Ok(FunctionValue::Integer(81))));
}

#[test]
fn replay_against_harmless_base_edit_still_replays_full_log() {
    let artifacts = fixture_with_two_session_mutations();
    // Add an unrelated function and a comment to the base. Neither
    // affects the mutations' targets.
    let edited = format!(
        "{}\n\n// harmless\n\ndefine function answer()\n  42\nend;\n",
        artifacts.pristine_source
    );
    let new_base = build_source_file(&edited);

    let outcome = artifacts.replay_against(&new_base);

    assert!(
        outcome.failed.is_none(),
        "harmless edit should still replay: {:?}",
        outcome.failed
    );
    assert_eq!(outcome.applied.len(), 2);

    let square = run_scalar(&outcome.artifacts, "score_square");
    assert!(matches!(square, Ok(FunctionValue::Integer(49))));
    let triangle = run_scalar(&outcome.artifacts, "score_triangle");
    assert!(matches!(triangle, Ok(FunctionValue::Integer(81))));
    // The unrelated function is reachable on the ephemeral artifacts.
    let answer = run_scalar(&outcome.artifacts, "answer");
    assert!(matches!(answer, Ok(FunctionValue::Integer(42))));
}

#[test]
fn replay_against_base_without_target_generic_fails_at_first_mutation() {
    let artifacts = fixture_with_two_session_mutations();
    // New base has no classes and no generics; sem.generics is empty,
    // so the original GenericFunctionId(0) is out of range. (Leaving
    // the fixture's classes in would synthesize setter generics that
    // occupy id 0, turning this into the GenericNameMismatch case
    // covered by the swap-name test below.)
    let new_text = "\
define function noop()
  0
end;
";
    let new_base = build_source_file(new_text);
    let snapshot_log = artifacts.mutations().to_vec();

    let outcome = artifacts.replay_against(&new_base);

    let failure = outcome
        .failed
        .expect("removed-generic base should surface a replay failure");
    // First mutation targets the area generic; with area gone, the
    // first entry fails. mutation_id 0, log_index 0, cause is
    // UnknownGeneric because the original GenericFunctionId no
    // longer resolves in the new base's sem module.
    assert_eq!(failure.mutation_id, 0);
    assert_eq!(failure.log_index, 0);
    assert!(
        matches!(failure.cause, MutationError::UnknownGeneric { .. }),
        "expected UnknownGeneric, got {:?}",
        failure.cause
    );
    assert!(outcome.applied.is_empty());

    // Original session is unchanged after the failed replay.
    assert_eq!(artifacts.mutations(), snapshot_log.as_slice());
}

#[test]
fn replay_against_base_with_reordered_generic_id_fails_with_name_mismatch() {
    // Construct a new base where the area generic is still present but
    // a fresh generic `score` is declared before it, pushing area to
    // id 1. The replay still carries the original
    // GenericFunctionId(0) on each entry; in the new sem id 0 is now
    // `score`, while the method source resolves `area` to id 1.
    // 1 != 0 triggers GenericNameMismatch, which is the right
    // failure to surface: a silent application onto whatever generic
    // happens to sit at id 0 would be a worse outcome than a
    // structured "you reordered generics; replay can't tell whether
    // you meant the old id or the same-named one" error.
    let artifacts = fixture_with_two_session_mutations();
    let new_text = "\
define class <circle> (<object>)
  slot radius :: <integer>;
end;

define class <square> (<object>)
  slot side :: <integer>;
end;

define class <triangle> (<object>)
  slot base :: <integer>;
end;

define generic score(x);

define generic area(x);

define method score(c :: <circle>)
  c.radius
end;

define method area(c :: <circle>)
  c.radius * c.radius
end;
";
    let new_base = build_source_file(new_text);

    let outcome = artifacts.replay_against(&new_base);

    let failure = outcome
        .failed
        .expect("reordered-generic base should surface a replay failure");
    assert_eq!(failure.mutation_id, 0);
    assert_eq!(failure.log_index, 0);
    match &failure.cause {
        MutationError::GenericNameMismatch {
            expected, actual, ..
        } => {
            assert_eq!(expected, "score");
            assert_eq!(actual, "area");
        }
        other => panic!("expected GenericNameMismatch, got {other:?}"),
    }
    assert!(outcome.applied.is_empty());
}

#[test]
fn replay_against_base_without_specializer_class_fails_at_second_mutation() {
    let artifacts = fixture_with_two_session_mutations();
    // New base removes the <triangle> class. The first mutation
    // (area on <square>) still applies; the second (area on
    // <triangle>) does not.
    let new_text = "\
define class <circle> (<object>)
  slot radius :: <integer>;
end;

define class <square> (<object>)
  slot side :: <integer>;
end;

define generic area(x);

define method area(c :: <circle>)
  c.radius * c.radius
end;

define function score_circle()
  area(make(<circle>, radius: 10))
end;

define function score_square()
  area(make(<square>, side: 7))
end;
";
    let new_base = build_source_file(new_text);
    let snapshot_log = artifacts.mutations().to_vec();

    let outcome = artifacts.replay_against(&new_base);

    let failure = outcome
        .failed
        .expect("removed-class base should surface a replay failure");
    assert_eq!(failure.mutation_id, 1);
    assert_eq!(failure.log_index, 1);
    // Cause is SemanticFailed and carries an UnresolvedClass
    // diagnostic naming the missing <triangle> class. The error
    // taxonomy is the valuable part of replay: callers can
    // distinguish "this generic is gone" from "this class is gone"
    // without parsing diagnostic prose.
    match &failure.cause {
        MutationError::SemanticFailed { diagnostics } => {
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.code == DiagnosticCode::UnresolvedClass),
                "expected UnresolvedClass diagnostic, got {:?}",
                diagnostics.iter().map(|d| d.code).collect::<Vec<_>>()
            );
        }
        other => panic!("expected SemanticFailed, got {other:?}"),
    }
    // The first mutation succeeded against the edited base.
    assert_eq!(outcome.applied.len(), 1);
    assert_eq!(outcome.applied[0].mutation_id, 0);

    // The ephemeral session has the first mutation applied; dispatch
    // for square works there even though the original session is
    // unchanged.
    let square = run_scalar(&outcome.artifacts, "score_square");
    assert!(matches!(square, Ok(FunctionValue::Integer(49))));

    assert_eq!(artifacts.mutations(), snapshot_log.as_slice());
}

#[test]
fn replay_against_base_that_already_defines_square_method_fails_with_duplicate() {
    // The session's mutation log adds area(<square>) at id 0. If the
    // replay's new base already defines area(<square>) as a source
    // method, the replayed entry collides with the pre-existing
    // method on the same specializer vector. The apply path surfaces
    // DuplicateSpecializer, and replay must propagate that cause
    // unchanged - the error taxonomy is the load-bearing part of
    // replay, and DuplicateSpecializer is listed in eop_mutation.md
    // as a concrete replay failure mode.
    let artifacts = fixture_with_two_session_mutations();
    let new_text = "\
define class <circle> (<object>)
  slot radius :: <integer>;
end;

define class <square> (<object>)
  slot side :: <integer>;
end;

define class <triangle> (<object>)
  slot base :: <integer>;
end;

define generic area(x);

define method area(c :: <circle>)
  c.radius * c.radius
end;

define method area(s :: <square>)
  s.side + 1
end;
";
    let new_base = build_source_file(new_text);
    let snapshot_log = artifacts.mutations().to_vec();

    let outcome = artifacts.replay_against(&new_base);

    let failure = outcome
        .failed
        .expect("duplicate-square base should surface a replay failure");
    assert_eq!(failure.mutation_id, 0);
    assert_eq!(failure.log_index, 0);
    assert!(
        matches!(failure.cause, MutationError::DuplicateSpecializer { .. }),
        "expected DuplicateSpecializer, got {:?}",
        failure.cause
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(artifacts.mutations(), snapshot_log.as_slice());
}

#[test]
fn replay_preserves_original_mutation_ids_and_finalizes_next_id_counter() {
    // Apply two mutations, rewind to the first, apply a third. The
    // live log is [id 0, id 2] with a gap at id 1 (the rewind dropped
    // id 1; the post-rewind apply got id 2 from the preserved
    // counter).
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("first mutation should succeed");
    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("second mutation should succeed");
    artifacts.rewind_to(Some(0)).expect("rewind should succeed");
    let next = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_TRIANGLE_METHOD.into(),
        })
        .expect("post-rewind mutation should succeed");
    assert_eq!(next.mutation_id, 2);
    let log_ids: Vec<u32> = artifacts
        .mutations()
        .iter()
        .map(|entry| entry.mutation_id)
        .collect();
    assert_eq!(log_ids, Vec::from([0u32, 2u32]));

    // Replay against the pristine base. The replayed log should
    // preserve the same ids (0 and 2), not reassign sequential ids.
    let pristine = build_source_file(&artifacts.pristine_source);
    let outcome = artifacts.replay_against(&pristine);

    assert!(
        outcome.failed.is_none(),
        "pristine replay should succeed: {:?}",
        outcome.failed
    );
    let replayed_ids: Vec<u32> = outcome
        .applied
        .iter()
        .map(|entry| entry.mutation_id)
        .collect();
    assert_eq!(replayed_ids, Vec::from([0u32, 2u32]));
    let ephemeral_ids: Vec<u32> = outcome
        .artifacts
        .mutations()
        .iter()
        .map(|entry| entry.mutation_id)
        .collect();
    assert_eq!(ephemeral_ids, Vec::from([0u32, 2u32]));

    // The ephemeral session's next-id counter is finalized to
    // max(applied_ids) + 1 = 3, not retained_count = 2. A subsequent
    // apply on the adopted artifacts would therefore get id 3; this
    // test asserts the counter directly to avoid having to invent a
    // fresh mutation that does not collide with the replayed log
    // (all three classes' area methods are already present, so any
    // ordinary apply on the area generic would be rejected).
    assert_eq!(outcome.artifacts.next_mutation_id, 3);
}

#[test]
fn apply_add_method_rejects_parse_failure_and_preserves_state() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    let before_methods = artifacts.sem.methods.clone();
    let before_keys = artifact_keys(&artifacts);
    let before_circle = run_scalar(&artifacts, "score_circle");

    let err = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: "define method !!! garbage".into(),
        })
        .expect_err("garbage source should be rejected");
    assert!(matches!(err, MutationError::ParseFailed { .. }));

    assert_eq!(artifacts.sem.methods, before_methods);
    assert_eq!(artifact_keys(&artifacts), before_keys);
    let after_circle = run_scalar(&artifacts, "score_circle");
    assert!(matches!(before_circle, Ok(FunctionValue::Integer(100))));
    assert!(matches!(after_circle, Ok(FunctionValue::Integer(100))));
    assert_eq!(artifacts.mutations().len(), 0);
}

#[test]
fn apply_add_method_rejects_semantic_failure_and_preserves_state() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    let before_methods = artifacts.sem.methods.clone();
    let before_keys = artifact_keys(&artifacts);

    let err = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: "define method area(x :: <does-not-exist>)\n  42\nend;".into(),
        })
        .expect_err("unknown class should be rejected");
    assert!(matches!(err, MutationError::SemanticFailed { .. }));

    assert_eq!(artifacts.sem.methods, before_methods);
    assert_eq!(artifact_keys(&artifacts), before_keys);
    assert_eq!(artifacts.mutations().len(), 0);
}

#[test]
fn apply_add_method_rejects_unknown_generic_id() {
    let mut artifacts = mutation_fixture();
    let missing = sem::GenericFunctionId(u32::MAX);
    let before_methods = artifacts.sem.methods.clone();

    let err = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: missing,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect_err("unknown generic should be rejected");
    assert!(matches!(err, MutationError::UnknownGeneric { generic } if generic == missing));
    assert_eq!(artifacts.sem.methods, before_methods);
    assert_eq!(artifacts.mutations().len(), 0);
}

#[test]
fn apply_add_method_rejects_duplicate_specializer() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    let before_methods = artifacts.sem.methods.clone();
    let before_keys = artifact_keys(&artifacts);

    // Duplicate of the existing area(<circle>) method.
    let err = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: "define method area(c :: <circle>)\n  c.radius\nend;".into(),
        })
        .expect_err("duplicate specializer should be rejected");
    assert!(matches!(err, MutationError::DuplicateSpecializer { .. }));

    assert_eq!(artifacts.sem.methods, before_methods);
    assert_eq!(artifact_keys(&artifacts), before_keys);
    assert_eq!(artifacts.mutations().len(), 0);
}

#[test]
fn apply_add_method_affected_artifacts_include_new_method_and_affected_generic() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    let area_definition = artifacts.sem.generics[area.0 as usize].definition;

    let outcome = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("mutation should succeed");

    let new_method_definition =
        artifacts.sem.methods[outcome.inserted_method().unwrap().0 as usize].definition;

    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::MethodLookup(new_method_definition))
    );
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::MethodLowering(new_method_definition))
    );
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::MethodTape(new_method_definition))
    );
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::GenericDispatcher(area_definition))
    );
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::LoweredModule)
    );
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::TapeProgram)
    );
    assert!(
        outcome
            .affected_artifacts
            .contains(&QueryArtifact::RuntimeResult)
    );

    // The grammar environment is untouched by an add-method mutation,
    // so EnvironmentResolution and GrammarStack must not be reported.
    assert!(
        !outcome
            .affected_artifacts
            .contains(&QueryArtifact::EnvironmentResolution)
    );
    assert!(
        !outcome
            .affected_artifacts
            .contains(&QueryArtifact::GrammarStack)
    );
}

#[test]
fn apply_add_method_affected_artifacts_exclude_unrelated_method_artifacts() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");

    // Capture pre-mutation per-method definitions for the original
    // source-origin method and the synthesized slot setters.
    let other_method_definitions: Vec<DefinitionId> = artifacts
        .sem
        .methods
        .iter()
        .map(|method| method.definition)
        .collect();

    let outcome = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("mutation should succeed");

    for definition in other_method_definitions {
        assert!(
            !outcome
                .affected_artifacts
                .contains(&QueryArtifact::MethodLookup(definition)),
            "unrelated method {definition:?} should not be in affected_artifacts MethodLookup"
        );
        assert!(
            !outcome
                .affected_artifacts
                .contains(&QueryArtifact::MethodLowering(definition)),
            "unrelated method {definition:?} should not be in affected_artifacts MethodLowering"
        );
        assert!(
            !outcome
                .affected_artifacts
                .contains(&QueryArtifact::MethodTape(definition)),
            "unrelated method {definition:?} should not be in affected_artifacts MethodTape"
        );
    }
}

#[test]
fn apply_add_method_leaves_unrelated_lowered_outputs_byte_equal() {
    let mut artifacts = mutation_fixture();
    let area = generic_id(&artifacts, "area");
    let original_function_count = artifacts.sem.functions.len();
    let original_ast_method_count = artifacts.ast.methods.len();
    let unrelated_function_id = artifacts
        .sem
        .functions
        .iter()
        .position(|function| function.name == "unrelated_constant")
        .map(|index| index as u32)
        .expect("fixture must contain an unrelated function");

    let before_lowered = artifacts
        .lowered
        .as_ref()
        .expect("baseline should lower cleanly")
        .clone();

    let _ = artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: area,
            method_source: MUTATION_SQUARE_METHOD.into(),
        })
        .expect("mutation should succeed");

    let after_lowered = artifacts
        .lowered
        .as_ref()
        .expect("post-mutation should lower cleanly");

    // A function that never invokes the affected generic stays
    // byte-equal at the same FunctionId. score_circle / score_square
    // call area() and so legitimately re-link to a shifted dispatcher
    // id; they are not in the unrelated set for this mutation.
    let before_unrelated = &before_lowered.functions[unrelated_function_id as usize];
    let after_unrelated = &after_lowered.functions[unrelated_function_id as usize];
    assert_eq!(
        before_unrelated, after_unrelated,
        "an unrelated user function must be byte-equal across an add-method mutation"
    );

    // Original source-origin method bodies sit at indices
    // [F .. F + M_orig_ast]. They are not touched by adding a sibling
    // method on the same generic, so they must also be byte-equal.
    let original_methods_end = original_function_count + original_ast_method_count;
    assert_eq!(
        &before_lowered.functions[original_function_count..original_methods_end],
        &after_lowered.functions[original_function_count..original_methods_end],
        "unrelated source-origin methods must be byte-equal across an add-method mutation"
    );
}

use alloc::vec;
use execution_tape::program::ValueType;
use interloko_model::condition::TypeErrorKind;
use interloko_model::contract::{Contract, ContractBreak, ContractPosition};
use interloko_model::sealing::Sealing;
use interloko_runtime::chooser::{Choice, OfferedRestart, UnhandledCondition};

const UNHANDLED_SAMPLE: &str = "define class <bad-sample> (<object>)\n  slot value :: <double-float>;\nend;\n\
         define class <skip-pixel> (<object>)\nend;\n\
         define function check(v :: <double-float>) => <double-float>\n  if (v < 0.0) signal(make(<bad-sample>, value: v)) else v end\nend;\n\
         define function pixel(v :: <double-float>) => <double-float>\n  handle check(v) with restart <skip-pixel> 0.5 end\nend;\n\
         define function main() => <double-float>\n  pixel(0.0 - 1.0) + 1.0\nend;";

struct Scripted<F>(F);

impl<F: FnMut(&UnhandledCondition<'_>) -> Choice> ConditionChooser for Scripted<F> {
    fn choose(&mut self, condition: &UnhandledCondition<'_>) -> Choice {
        (self.0)(condition)
    }
}

fn call_with_chooser(
    artifacts: &SessionArtifacts,
    chooser: &mut dyn ConditionChooser,
) -> Result<FunctionValue, FunctionCallError> {
    artifacts
        .call_function_with(
            "main",
            &[],
            None,
            CallServices {
                host_functions: None,
                chooser: Some(chooser),
            },
        )
        .map(|outcome| outcome.value)
}

const SHAPE_CAST: &str = "define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define class <square> (<shape>)\n  slot side :: <integer>;\nend;\n\
         define function radius-of(s :: <shape>) => <integer>\n  as(<circle>, s).radius\nend;\n\
         define function main() => <integer>\n  \
         let spare :: <circle> = make(<circle>, radius: 5);\n  \
         let wrong :: <square> = make(<square>, side: 2);\n  \
         radius-of(wrong) + spare.radius\nend;";

/// The first value of `class` in a suspended frame's registers.
fn register_of_class(condition: &UnhandledCondition<'_>, class: &str) -> Value {
    let class = condition.runtime.layout().class_id(class).expect("class");
    condition
        .frames
        .iter()
        .flat_map(|frame| &frame.registers)
        .map(|register| register.value.clone())
        .find(|value| condition.runtime.value_class(value) == Some(class))
        .expect("a frame holds a value of the class")
}

#[test]
fn a_failed_send_checks_and_adapts_a_callable_replacement() {
    // A send that finds no method takes a replacement for a typed
    // callable result as a boxed `<object>`: a non-callable fails the
    // entry check and signals again, and a callable is adapted to the
    // result's signature and called through it.
    let artifacts = CompilerSession::compile_source(
        "adder.loko",
        "define generic adder(x) => callable(<integer>) => <integer>;\n\
             define method adder(x :: <integer>) => callable(<integer>) => <integer>\n  \
             method (n :: <integer>) => <integer> n + x end\nend;\n\
             define function add-one(n :: <integer>) => <integer>\n  n + 1\nend;\n\
             define function main() => <integer>\n  \
             let spare :: <object> = add-one;\n  \
             let text :: <object> = \"no\";\n  \
             let f = adder(text);\n  \
             f(41)\nend;",
        RuntimeMode::CompileOnly,
    );
    // Typing sees the send has no method, and only warns.
    assert!(
        artifacts
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code == DiagnosticCode::TypingDispatchNoApplicableMethod),
        "{:?}",
        artifacts.diagnostics
    );
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut seen = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            if let Some(report) = condition.type_error() {
                seen.push(report.code);
                // The entry check resumes with the callable itself:
                // `add-one`'s value in `main`'s frame, before it boxed.
                let callable = condition
                    .frames
                    .iter()
                    .rev()
                    .flat_map(|frame| &frame.registers)
                    .map(|register| register.value.clone())
                    .find(|value| matches!(value, Value::Agg(_)))
                    .expect("a callable");
                return Choice::UseValue(vec![callable]);
            }
            assert!(condition.no_applicable_method().is_some());
            seen.push(String::from("no method"));
            Choice::UseValue(vec![register_of_class(condition, "<string>")])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(42), "{policy:?}");
        assert_eq!(seen, ["no method", "type-error.entry"]);
    }
}

#[test]
fn an_implicit_cast_signals_a_type_error_whose_use_value_continues() {
    // An `<object>` meeting an `<integer>` binding is checked there, as
    // `as` would check it, and `use-value` supplies the integer.
    let artifacts = CompilerSession::compile_source(
        "implicit.loko",
        "define function bump(o :: <object>) => <integer>\n  \
             let n :: <integer> = o;\n  n + 1\nend;\n\
             define function main() => <integer>\n  bump(\"forty-one\")\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let decision = artifacts
        .typing
        .decisions()
        .find(|decision| decision.check == typing::TypingCheck::Cast)
        .expect("the inserted cast's decision");
    assert_eq!(decision.origin, typing::CheckOrigin::Implicit);
    assert_eq!(decision.verdict, typing::TypingVerdict::Checked);
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut reports = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            reports.push(report);
            Choice::UseValue(vec![Value::I64(41)])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(42), "{policy:?}");
        let [report] = reports.as_slice() else {
            panic!("{policy:?}: {reports:?}");
        };
        assert_eq!(report.code, "type-error.cast");
        assert_eq!(report.expected, "<integer>");
        assert_eq!(report.site, typing_decision_object_id(decision));
    }
}

#[test]
fn a_failed_union_check_tests_its_replacement_again() {
    // `depth` takes an `<integer>` or a `<character>`: the call through
    // an untyped `<function>` reaches its entry check, and the implicit
    // check in `run` the direct call's argument. A replacement that is
    // still not one of the union's values signals again; a character
    // passes.
    let artifacts = CompilerSession::compile_source(
        "union.loko",
        "define function depth(n :: type-union(<integer>, <character>)) => <integer>\n  \
             if (instance?(n, <character>)) 10 else as(<integer>, n) end\nend;\n\
             define function through(f :: <function>, x) => <integer>\n  \
             as(<integer>, f(x))\nend;\n\
             define function run(o) => <integer>\n  \
             depth(o) + through(depth, o)\nend;\n\
             define function main() => <integer>\n  run(\"text\")\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut reports = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            let replacement = if reports.len() % 2 == 0 {
                register_of_class(condition, "<string>")
            } else {
                InterlokoHost::box_top_character('x')
            };
            reports.push(report);
            Choice::UseValue(vec![replacement])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(20), "{policy:?}");
        let codes = reports
            .iter()
            .map(|report| (report.code.as_str(), report.expected.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            [
                ("type-error.cast", "type-union(<integer>, <character>)"),
                ("type-error.cast", "type-union(<integer>, <character>)"),
                ("type-error.entry", "type-union(<integer>, <character>)"),
                ("type-error.entry", "type-union(<integer>, <character>)"),
            ],
            "{policy:?}"
        );
    }
}

#[test]
fn a_failed_cast_signals_a_type_error_and_checks_its_replacement() {
    let artifacts =
        CompilerSession::compile_source("cast.loko", SHAPE_CAST, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut reports = Vec::new();
        // A `<square>` is no better than the value that failed, so the
        // cast signals again; the `<circle>` passes.
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            assert!(condition.restarts.iter().any(|restart| matches!(
                restart,
                OfferedRestart::UseValue { types } if *types == [runtime::object_type()]
            )));
            let replacement = if reports.is_empty() {
                "<square>"
            } else {
                "<circle>"
            };
            // The condition holds the expected type as a type object,
            // which tells a replacement that passes from one that fails.
            let replacement = register_of_class(condition, replacement);
            assert_eq!(
                condition.runtime.value_is_type_instance(
                    execution_tape::host::ValueRef::from_value(&replacement),
                    &report.expected_type
                ),
                !reports.is_empty()
            );
            reports.push(report);
            Choice::UseValue(vec![replacement])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(10), "{policy:?}");
        let [first, second] = reports.as_slice() else {
            panic!("{policy:?}: {reports:?}");
        };
        assert_eq!(first.code, "type-error.cast");
        assert_eq!(first.expected, "<circle>");
        assert_eq!(first.value, "{<square>}");
        let function = artifacts
            .sem
            .functions
            .iter()
            .find(|function| function.name == "radius-of")
            .expect("radius-of");
        let decision = artifacts
            .typing
            .decisions()
            .find(|decision| decision.owner == function.definition)
            .expect("the cast's decision");
        assert_eq!(first.site, typing_decision_object_id(decision));
        // The bad replacement is reported at the same site.
        assert_eq!(second, first);
    }
}

#[test]
fn a_comparison_does_not_narrow_through_a_conversion_that_may_fail() {
    // When `as(<i32>, n)` fails, `use-value` supplies the `7i32` the
    // comparison sees, so the then branch says nothing about `n`. Had
    // typing narrowed `n` to 7 there, `codegen: proved` would add without
    // an overflow check.
    let mut sources = Vec::new();
    for test in [
        "as(<i32>, n) = 7i32",
        "as(<i32>, n) < 8i32",
        "7u32 = as(<u32>, n)",
    ] {
        sources.push(format!(
            "define function pick(n :: <integer>) => <integer>\n  \
                 if ({test}) n + 9223372036854775000 else 0 end\nend;\n\
                 define function main() => <integer>\n  pick(4294967303)\nend;"
        ));
    }
    for source in &sources {
        let artifacts =
            CompilerSession::compile_source("narrow.loko", source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{source}");
        let mut outcomes = Vec::new();
        for policy in lower::CodegenPolicy::ALL {
            let artifacts = artifacts.with_codegen_policy(*policy);
            let mut codes = Vec::new();
            let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
                let report = condition.type_error().expect("a type error");
                let choice = match report.kind() {
                    Some(TypeErrorKind::Range) => {
                        match condition.restarts.iter().find_map(|restart| match restart {
                            OfferedRestart::UseValue { types } => Some(types.to_vec()),
                            _ => None,
                        }) {
                            Some(types) if types == [execution_tape::program::ValueType::U32] => {
                                Choice::UseValue(vec![Value::U32(7)])
                            }
                            _ => Choice::UseValue(vec![Value::I32(7)]),
                        }
                    }
                    _ => Choice::UseValue(vec![Value::I64(-1)]),
                };
                codes.push(report.code);
                choice
            });
            let value = call_with_chooser(&artifacts, &mut chooser).expect("resumes");
            outcomes.push((codes, value));
        }
        assert_eq!(
            outcomes[0],
            (
                vec![
                    String::from("type-error.range"),
                    String::from("type-error.overflow")
                ],
                FunctionValue::Integer(-1)
            ),
            "{source}"
        );
        assert_eq!(outcomes[0], outcomes[1], "{source}");
    }
}

#[test]
fn a_type_error_the_program_signals_is_an_ordinary_condition() {
    // It has a failed check's slots, but no check signalled it: its
    // `use-value` is what the `signal` returns, and an unhandled one
    // ends the run as any unhandled condition does.
    let artifacts = CompilerSession::compile_source(
        "mine.loko",
        "define function main() => <integer>\n  \
             signal(make(<type-error>, value: 1, expected-type: <string>, \
             site: \"mine\", code: \"type-error.cast\"))\nend;",
        RuntimeMode::RunMain,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let result = artifacts.runtime_result.as_ref().expect("main ran");
    assert_eq!(
        result.code(),
        Some(DiagnosticCode::RuntimeUnhandledCondition)
    );
    assert_eq!(result.to_string(), "unhandled condition <type-error>");
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        assert!(!condition.failed_check);
        assert_eq!(condition.type_error(), None);
        Choice::UseValue(vec![Value::I64(5)])
    });
    assert_eq!(
        call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
        FunctionValue::Integer(5)
    );
}

#[test]
fn rejected_character_arguments_signal_and_retry_with_the_replacement() {
    // `as(<character>, i)` rejects a surrogate and `digit-value` a
    // letter. Each replacement is checked again: an invalid one signals
    // again, and a valid one finishes the call.
    let artifacts = CompilerSession::compile_source(
        "chars.loko",
        "define function main() => <integer>\n  \
             let c = as(<character>, 55296);\n  \
             as(<integer>, c) * 10 + digit-value('x')\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut seen = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            assert_eq!(report.kind(), Some(TypeErrorKind::Range));
            assert_eq!(report.expected, "<character>");
            seen.push(report.value.clone());
            match seen.len() {
                1 => {
                    assert_eq!(use_value_types(condition), [ValueType::I64]);
                    Choice::UseValue(vec![Value::I64(0x11_0000)])
                }
                2 => Choice::UseValue(vec![Value::I64(7)]),
                3 => {
                    assert_eq!(use_value_types(condition), [ValueType::U32]);
                    Choice::UseValue(vec![Value::U32(0xD800)])
                }
                _ => Choice::UseValue(vec![Value::U32(u32::from('4'))]),
            }
        });
        assert_eq!(
            call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
            FunctionValue::Integer(74)
        );
        assert_eq!(seen, ["55296", "1114112", "'x'", "55296"], "{policy:?}");
    }
}

#[test]
fn failed_range_and_overflow_checks_resume_with_the_supplied_result() {
    let artifacts = CompilerSession::compile_source(
        "scalar.loko",
        "define function narrow(n :: <integer>) => <i32>\n  as(<i32>, n)\nend;\n\
             define function sum(a :: <integer>, b :: <integer>) => <integer>\n  a + b\nend;\n\
             define function main() => <integer>\n  \
             as(<integer>, narrow(5000000000)) + sum(9223372036854775807, 1)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut codes = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            let choice = match report.kind() {
                Some(TypeErrorKind::Range) => {
                    assert_eq!(report.value, "5000000000");
                    assert_eq!(report.expected, "<i32>");
                    Choice::UseValue(vec![Value::I32(7)])
                }
                Some(TypeErrorKind::Overflow) => {
                    assert_eq!(report.value, "#[9223372036854775807, 1]");
                    assert_eq!(report.expected, "<integer>");
                    Choice::UseValue(vec![Value::I64(35)])
                }
                kind => panic!("unexpected {kind:?}"),
            };
            codes.push(report.code);
            choice
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(42), "{policy:?}");
        assert_eq!(codes, ["type-error.range", "type-error.overflow"]);
    }
}

#[test]
fn collection_access_failures_resume_with_a_replacement() {
    // An index outside a vector reports the vector's indices and takes
    // a replacement index, checked again; a missing table key takes the
    // element itself.
    let artifacts = CompilerSession::compile_source(
        "collections.loko",
        "define function main() => <integer>\n  \
             let v = make(<vector>, size: 3, fill: 10);\n  \
             v[2] := 30;\n  \
             let t = make(<table>);\n  \
             as(<integer>, v[5]) + as(<integer>, t[7])\nend;",
        RuntimeMode::CompileOnly,
    );
    // Typing sees the send has no method, and only warns.
    assert!(
        artifacts
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code == DiagnosticCode::TypingDispatchNoApplicableMethod),
        "{:?}",
        artifacts.diagnostics
    );
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut seen = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            if let Some(report) = condition.type_error() {
                assert_eq!(report.kind(), Some(TypeErrorKind::Range));
                assert_eq!(report.expected, "limited(<integer>, min: 0, max: 2)");
                seen.push(report.value.clone());
                // -1 is no index either, so it fails again; 2 passes.
                return Choice::UseValue(vec![Value::I64(if seen.len() == 1 { -1 } else { 2 })]);
            }
            let not_found = condition.runtime.layout().class_id("<not-found-error>");
            assert_eq!(Some(condition.class), not_found);
            seen.push(String::from("not found"));
            let key = condition
                .runtime
                .read_slot(condition.condition, interloko_model::SlotId(1))
                .expect("the key");
            Choice::UseValue(vec![key])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(37), "{policy:?}");
        assert_eq!(seen, ["5", "-1", "not found"]);
    }
}

#[test]
fn failed_conversions_report_their_operand_and_resume_with_the_supplied_result() {
    // Each conversion and shift count fails once; every report names the
    // operand as given and `use-value` supplies the result in its place.
    let artifacts = CompilerSession::compile_source(
        "convert.loko",
        "define function to-u32(n :: <integer>) => <u32>\n  as(<u32>, n)\nend;\n\
             define function to-i32(n :: <u32>) => <i32>\n  as(<i32>, n)\nend;\n\
             define function flip(n :: <i32>) => <u32>\n  as(<u32>, n)\nend;\n\
             define function single(x :: <single-float>) => <u32>\n  as(<u32>, x)\nend;\n\
             define function whole(x :: <double-float>) => <integer>\n  as(<integer>, x)\nend;\n\
             define function shl(x :: <i32>, n :: <i32>) => <i32>\n  shift-left(x, n)\nend;\n\
             define function narrow(n :: <integer>) => <i32>\n  as(<i32>, n)\nend;\n\
             define function signed(x :: <double-float>) => <i32>\n  as(<i32>, x)\nend;\n\
             define function unsigned(x :: <double-float>) => <u32>\n  as(<u32>, x)\nend;\n\
             define function main() => <integer>\n  \
             as(<integer>, narrow(5000000000)) + as(<integer>, signed(2.5))\n    \
             + as(<integer>, unsigned(-1.0))\n    \
             + as(<integer>, to-u32(-1)) + as(<integer>, to-i32(4294967295u32))\n    \
             + as(<integer>, flip(-5i32)) + as(<integer>, single(1.5f32))\n    \
             + whole(9223372036854775808.0) + whole(-0.0)\n    \
             + as(<integer>, shl(1i32, -1i32)) + as(<integer>, shl(1i32, 32i32))\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut reports = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            let types = condition.restarts.iter().find_map(|restart| match restart {
                OfferedRestart::UseValue { types } => Some(types.to_vec()),
                _ => None,
            });
            let replacement = match types.as_deref() {
                Some([execution_tape::program::ValueType::U32]) => Value::U32(1),
                Some([execution_tape::program::ValueType::I32]) => Value::I32(2),
                _ => Value::I64(4),
            };
            reports.push((report.code, report.value, report.expected));
            Choice::UseValue(vec![replacement])
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(18), "{policy:?}");
        let count = "limited(<integer>, min: 0, max: 31)";
        let range = |value: &str, expected: &str| {
            (
                String::from("type-error.range"),
                String::from(value),
                String::from(expected),
            )
        };
        assert_eq!(
            reports,
            [
                range("5000000000", "<i32>"),
                range("2.5", "<i32>"),
                range("-1.0", "<u32>"),
                range("-1", "<u32>"),
                range("4294967295", "<i32>"),
                range("-5", "<u32>"),
                range("1.5f32", "<u32>"),
                range("9.223372036854776e18", "<integer>"),
                range("-1", count),
                range("32", count),
            ],
            "{policy:?}"
        );
    }
}

/// `pick` and `area` have methods for `<circle>` only; `main` sends both
/// a `<square>`. `pick` promises a `<circle>` and `area` a result from 0
/// to 100, so their dispatchers check a `use-value` replacement.
const NO_METHOD: &str = "define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define class <square> (<shape>)\n  slot side :: <integer>;\nend;\n\
         define generic pick(s :: <shape>) => <circle>;\n\
         define method pick(c :: <circle>) => <circle>\n  c\nend;\n\
         define generic area(s :: <shape>) => limited(<integer>, min: 0, max: 100);\n\
         define method area(c :: <circle>) => limited(<integer>, min: 0, max: 100)\n  \
         3 * c.radius * c.radius\nend;\n\
         define function measure(s :: <shape>) => <integer>\n  pick(s).radius + area(s)\nend;\n\
         define function main() => <integer>\n  \
         let spare :: <circle> = make(<circle>, radius: 5);\n  \
         let wrong :: <square> = make(<square>, side: 2);\n  \
         measure(wrong) + spare.radius\nend;";

/// What one break saw: the condition's class and code, and for a failed
/// send its generic and argument classes.
fn break_summary(condition: &UnhandledCondition<'_>) -> (String, String, String) {
    let class = condition
        .runtime
        .layout()
        .class(condition.class)
        .map(|class| class.name.clone())
        .unwrap_or_default();
    match (condition.no_applicable_method(), condition.type_error()) {
        (Some(report), _) => (
            class,
            report.code,
            format!("{}({})", report.generic, report.argument_classes.join(", ")),
        ),
        (None, Some(report)) => (class, report.code, report.expected),
        (None, None) => (class, String::new(), String::new()),
    }
}

#[test]
fn a_send_that_finds_no_method_signals_and_checks_its_replacement() {
    let artifacts = CompilerSession::compile_source("sends.loko", NO_METHOD, RuntimeMode::RunMain);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let result = artifacts.runtime_result.as_ref().expect("main ran");
    assert_eq!(
        result.code(),
        Some(DiagnosticCode::DispatchNoApplicableMethod)
    );
    assert_eq!(
        result.to_string(),
        "unhandled condition <no-applicable-method>: dispatch.no-applicable-method: \
             no method of pick applies to (<square>), called with ({<square>})"
    );
    let mut outcomes = Vec::new();
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut seen = Vec::new();
        // `pick`: a `<square>` is not the `<circle>` it promises, so the
        // dispatcher signals a `<type-error>`, whose `<circle>` passes.
        // `area`: 500 is outside its range, and 4 is inside.
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let summary = break_summary(condition);
            let choice = match (seen.len(), condition.no_applicable_method()) {
                (0, Some(report)) => {
                    assert!(condition.failed_check);
                    assert_eq!(report.arguments, ["{<square>}"]);
                    // The dispatcher signals; the sender is the frame to
                    // retry.
                    let [dispatcher, measure, ..] = condition.frames else {
                        panic!("frames");
                    };
                    assert!(matches!(
                        dispatcher.code.definition,
                        Some(interloko_runtime::code::Definition::Generic(_))
                    ));
                    assert!(!dispatcher.code.is_retryable());
                    assert!(measure.code.is_retryable());
                    assert!(condition.restarts.iter().any(|restart| matches!(
                        restart,
                        OfferedRestart::UseValue { types } if *types == [runtime::object_type()]
                    )));
                    Choice::UseValue(vec![register_of_class(condition, "<square>")])
                }
                (1, None) => Choice::UseValue(vec![register_of_class(condition, "<circle>")]),
                (2, Some(_)) => Choice::UseValue(vec![Value::I64(500)]),
                (3, None) => Choice::UseValue(vec![Value::I64(4)]),
                (count, report) => panic!("{policy:?}: break {count}: {report:?}"),
            };
            seen.push(summary);
            choice
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        outcomes.push((seen, value));
    }
    let pick = |class: &str, code: &str, detail: &str| {
        (
            String::from(class),
            String::from(code),
            String::from(detail),
        )
    };
    assert_eq!(
        outcomes[0],
        (
            vec![
                pick(
                    "<no-applicable-method>",
                    "dispatch.no-applicable-method",
                    "pick(<square>)"
                ),
                pick("<type-error>", "type-error.entry", "<circle>"),
                pick(
                    "<no-applicable-method>",
                    "dispatch.no-applicable-method",
                    "area(<square>)"
                ),
                pick(
                    "<type-error>",
                    "type-error.range",
                    "limited(<integer>, min: 0, max: 100)"
                ),
            ],
            FunctionValue::Integer(14)
        )
    );
    // Proved code elides nothing on the assumption that a send either
    // finds a method or never returns.
    assert_eq!(outcomes[0], outcomes[1]);
}

#[test]
fn a_replacement_of_the_wrong_kind_is_an_invalid_choice() {
    let artifacts =
        CompilerSession::compile_source("sends.loko", NO_METHOD, RuntimeMode::CompileOnly);
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(1)]));
    let Err(FunctionCallError::Trap { .. }) = call_with_chooser(&artifacts, &mut chooser) else {
        panic!("an integer cannot stand in for a <circle>");
    };
}

/// A program that passes `argument`, as an `<object>`, through an
/// untyped `<callable>` to a function taking and returning `parameter`,
/// and returns its result as `result`. A `<circle>` result returns its
/// radius.
fn through_a_callable(parameter: &str, argument: &str, result: &str) -> String {
    let (main, finish) = if result == "<circle>" {
        ("<integer>", ".radius")
    } else {
        (result, "")
    };
    format!(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
             define function take(x :: {parameter}) => {parameter}\n  x\nend;\n\
             define function call(f :: <callable>, x :: <object>) => {result}\n  f(x)\nend;\n\
             define function main() => {main}\n  \
             let spare :: <circle> = make(<circle>, radius: 5);\n  \
             let wrong :: <square> = make(<square>, side: 2);\n  \
             call(take, {argument}){finish}\nend;"
    )
}

/// A runtime object of `class` in a frame's registers, not a boxed
/// `<object>` holding one.
fn object_of_class(condition: &UnhandledCondition<'_>, class: &str) -> Value {
    let class = condition.runtime.layout().class_id(class).expect("class");
    condition
        .frames
        .iter()
        .flat_map(|frame| &frame.registers)
        .map(|register| register.value.clone())
        .find(|value| {
            matches!(value, Value::Obj(object)
                    if ValueType::Obj(object.host_type) == runtime::object_type())
                && condition.runtime.value_class(value) == Some(class)
        })
        .expect("a frame holds an object of the class")
}

/// The use-value replacement types the condition being chosen offers.
fn use_value_types(condition: &UnhandledCondition<'_>) -> Vec<ValueType> {
    condition
        .restarts
        .iter()
        .find_map(|restart| match restart {
            OfferedRestart::UseValue { types } => Some(types.to_vec()),
            _ => None,
        })
        .expect("use-value is offered")
}

/// Runs `source`'s `main` under each codegen policy, choosing with
/// `choose` (given how many breaks came before) and returning the
/// reports and the value of each run.
fn breaks_under_each_policy(
    source: &str,
    mut choose: impl FnMut(usize, &UnhandledCondition<'_>) -> Choice,
) -> Vec<(Vec<interloko_runtime::TypeErrorReport>, FunctionValue)> {
    let artifacts =
        CompilerSession::compile_source("callable.loko", source, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new(), "{source}");
    lower::CodegenPolicy::ALL
        .iter()
        .map(|policy| {
            let artifacts = artifacts.with_codegen_policy(*policy);
            let mut reports = Vec::new();
            let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
                assert!(condition.failed_check);
                let choice = choose(reports.len(), condition);
                reports.push(condition.type_error().expect("a type error"));
                choice
            });
            let value = call_with_chooser(&artifacts, &mut chooser)
                .unwrap_or_else(|error| panic!("{policy:?}: {error}"));
            (reports, value)
        })
        .collect()
}

/// The EOP id of the decision for the entry check `function` makes on
/// its first parameter.
fn entry_site(artifacts: &SessionArtifacts, function: &str) -> String {
    let function = artifacts
        .sem
        .functions
        .iter()
        .find(|candidate| candidate.name == function)
        .expect("function");
    let check = function.entry_checks.first().expect("an entry check");
    let decision = artifacts
        .typing
        .decisions()
        .find(|decision| decision.owner == function.definition && decision.site == check.site)
        .expect("the entry check's decision");
    typing_decision_object_id(decision)
}

#[test]
fn a_number_of_the_wrong_class_signals_at_a_callable_entry_and_takes_a_replacement() {
    // `take` wants a `<double-float>`; the `<integer>` 3 arrives boxed,
    // and its entry check signals rather than the call trapping. The
    // replacement is a `double`, the entry's register type.
    let source = through_a_callable("<double-float>", "3", "<double-float>");
    let artifacts =
        CompilerSession::compile_source("callable.loko", &source, RuntimeMode::CompileOnly);
    let site = entry_site(&artifacts, "take");
    let runs = breaks_under_each_policy(&source, |_, condition| {
        assert_eq!(use_value_types(condition), [ValueType::F64]);
        Choice::UseValue(vec![Value::F64(1.5)])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::Float(1.5));
        let [report] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(report.kind(), Some(TypeErrorKind::Entry));
        assert_eq!(report.value, "3");
        assert_eq!(report.site, site);
    }
    // A replacement of another kind is not a `double`: an invalid choice.
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(1)]));
    let Err(FunctionCallError::Trap { .. }) = call_with_chooser(&artifacts, &mut chooser) else {
        panic!("an integer cannot stand in for a <double-float>");
    };
}

#[test]
fn an_integer_out_of_a_callables_i32_range_takes_an_i32_replacement() {
    let source = through_a_callable("<i32>", "5000000000", "<i32>");
    let runs = breaks_under_each_policy(&source, |_, condition| {
        assert_eq!(use_value_types(condition), [ValueType::I32]);
        Choice::UseValue(vec![Value::I32(7)])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::I32(7));
        let [report] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(report.kind(), Some(TypeErrorKind::Range));
        assert_eq!(report.value, "5000000000");
    }
    let artifacts =
        CompilerSession::compile_source("callable.loko", &source, RuntimeMode::CompileOnly);
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(7)]));
    let Err(FunctionCallError::Trap { .. }) = call_with_chooser(&artifacts, &mut chooser) else {
        panic!("an <integer> register cannot stand in for an <i32>");
    };
}

#[test]
fn a_boxed_object_of_the_wrong_class_is_checked_again_at_a_callable_entry() {
    // The `<square>` replacement fails the same entry check; the
    // `<circle>` passes.
    let source = through_a_callable("<circle>", "wrong", "<circle>");
    let artifacts =
        CompilerSession::compile_source("callable.loko", &source, RuntimeMode::CompileOnly);
    let site = entry_site(&artifacts, "take");
    let runs = breaks_under_each_policy(&source, |seen, condition| {
        assert_eq!(use_value_types(condition), [runtime::object_type()]);
        let class = if seen == 0 { "<square>" } else { "<circle>" };
        Choice::UseValue(vec![object_of_class(condition, class)])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::Integer(5), "the spare's radius");
        let [first, second] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(first.kind(), Some(TypeErrorKind::Entry));
        assert_eq!(first.value, "{<square>}");
        assert_eq!(first.site, site);
        assert_eq!(second, first);
    }
}

#[test]
fn a_callables_result_is_unboxed_where_it_lands_and_takes_a_replacement() {
    // `take` returns the `<object>` it was given, a string, where `call`
    // wants a `<double-float>`: the unboxing at the call signals.
    let source = through_a_callable("<object>", "\"seven\"", "<double-float>");
    let runs = breaks_under_each_policy(&source, |_, condition| {
        assert_eq!(use_value_types(condition), [ValueType::F64]);
        Choice::UseValue(vec![Value::F64(2.5)])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::Float(2.5));
        let [report] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(report.kind(), Some(TypeErrorKind::Cast));
        assert_eq!(report.value, "\"seven\"");
    }
}

#[test]
fn an_untyped_callable_entering_typed_code_is_adapted_and_checks_its_results() {
    // `twice` calls `g` statically as the `callable(<integer>) =>
    // <integer>` it declares; the `g` it is handed from untyped code
    // returns a `<double-float>`, which the adapter `g` got where it
    // entered rejects. Its replacement is an `<integer>`, the register's
    // kind.
    let source = "define function twice(g :: callable(<integer>) => <integer>) => <integer>\n  \
             g(g(1))\nend;\n\
             define function apply-untyped(f :: <callable>, g :: <callable>) => <integer>\n  \
             f(g)\nend;\n\
             define function main() => <integer>\n  \
             apply-untyped(twice, method (x :: <integer>) => <double-float> 1.5 end)\nend;";
    let runs = breaks_under_each_policy(source, |seen, condition| {
        assert_eq!(use_value_types(condition), [ValueType::I64]);
        Choice::UseValue(vec![Value::I64(i64::try_from(seen).unwrap_or(0) + 5)])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::Integer(6));
        let [first, second] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(first.kind(), Some(TypeErrorKind::Entry));
        assert_eq!(first.value, "1.5");
        assert_eq!(first.site, "entry:callable(<integer>) => <integer>:0");
        assert_eq!(second, first);
    }
    // A `double` replacement is not of the register's kind.
    let artifacts =
        CompilerSession::compile_source("callable.loko", source, RuntimeMode::CompileOnly);
    let mut chooser =
        Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::F64(1.0)]));
    let Err(FunctionCallError::Trap { .. }) = call_with_chooser(&artifacts, &mut chooser) else {
        panic!("a <double-float> cannot stand in for the adapter's <integer>");
    };
}

#[test]
fn a_non_boolean_signals_at_a_boolean_callable_entry_and_takes_a_boolean() {
    // `take` wants a `<boolean>`; the `<integer>` 3 arrives boxed, and
    // its entry signals. The replacement is a `bool`, the register's
    // kind; an `<integer>` is an invalid choice.
    let source = through_a_callable("<boolean>", "3", "<boolean>");
    let artifacts =
        CompilerSession::compile_source("callable.loko", &source, RuntimeMode::CompileOnly);
    let site = entry_site(&artifacts, "take");
    let runs = breaks_under_each_policy(&source, |_, condition| {
        assert_eq!(use_value_types(condition), [ValueType::Bool]);
        Choice::UseValue(vec![Value::Bool(true)])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::Boolean(true));
        let [report] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(report.kind(), Some(TypeErrorKind::Entry));
        assert_eq!(report.value, "3");
        assert_eq!(report.site, site);
    }
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(1)]));
    let Err(FunctionCallError::Trap { .. }) = call_with_chooser(&artifacts, &mut chooser) else {
        panic!("an integer cannot stand in for a <boolean>");
    };
}

#[test]
fn a_non_function_signals_at_a_function_callable_entry_and_takes_a_callable() {
    // `take` wants a `<function>`; the `<integer>` 3 arrives boxed, and
    // its entry signals. The replacement is a callable value, the
    // register's kind: `main`'s first, `inc`. An `<integer>` is an
    // invalid choice.
    let source = "define function inc(x :: <integer>) => <integer>\n  x + 1\nend;\n\
             define function take(f :: <function>) => <integer>\n  \
             let r :: <integer> = f(41);\n  r\nend;\n\
             define function call(g :: <callable>, x :: <object>) => <integer>\n  \
             g(x)\nend;\n\
             define function main() => <integer>\n  \
             let spare :: <function> = inc;\n  call(take, 3)\nend;";
    let artifacts =
        CompilerSession::compile_source("callable.loko", source, RuntimeMode::CompileOnly);
    let runs = breaks_under_each_policy(source, |_, condition| {
        assert_eq!(use_value_types(condition), [ValueType::Agg]);
        let main = condition.frames.last().expect("main's frame");
        let spare = main
            .registers
            .iter()
            .filter(|register| matches!(register.value, Value::Agg(_)))
            .min_by_key(|register| register.register)
            .expect("a callable in main");
        Choice::UseValue(vec![spare.value.clone()])
    });
    for (reports, value) in runs {
        assert_eq!(value, FunctionValue::Integer(42));
        let [report] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(report.kind(), Some(TypeErrorKind::Entry));
        assert_eq!(report.value, "3");
    }
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(1)]));
    let Err(FunctionCallError::Trap { .. }) = call_with_chooser(&artifacts, &mut chooser) else {
        panic!("an integer cannot stand in for a <function>");
    };
}

#[test]
fn values_of_the_parameter_class_cross_a_callable_unchanged() {
    for (parameter, argument, result, value) in [
        ("<i32>", "41", "<i32>", FunctionValue::I32(41)),
        ("<u32>", "41", "<integer>", FunctionValue::Integer(41)),
        (
            "<single-float>",
            "1.5f32",
            "<single-float>",
            FunctionValue::SingleFloat(1.5),
        ),
        ("<object>", "41", "<integer>", FunctionValue::Integer(41)),
        ("<boolean>", "#t", "<boolean>", FunctionValue::Boolean(true)),
        (
            "<character>",
            "'a'",
            "<character>",
            FunctionValue::Character('a'),
        ),
    ] {
        let source = through_a_callable(parameter, argument, result);
        let runs = breaks_under_each_policy(&source, |_, condition| {
            panic!("{parameter}: {:?}", condition.type_error())
        });
        for (_, actual) in runs {
            assert_eq!(actual, value, "{parameter}");
        }
    }
}

#[test]
fn a_non_character_signals_at_a_character_callable_entry() {
    // `take` wants a `<character>`; the `<integer>` 3 arrives boxed and
    // its entry signals. A `use-value` replacement arrives boxed too and
    // is checked again, so a `u32` that is not a scalar value never
    // reaches the character register.
    let source = through_a_callable("<character>", "3", "<character>");
    let runs = breaks_under_each_policy(&source, |_, condition| {
        let report = condition.type_error().expect("a type error");
        assert_eq!(report.kind(), Some(TypeErrorKind::Entry));
        assert_eq!(report.value, "3");
        assert_eq!(use_value_types(condition), [ValueType::U32]);
        Choice::UseValue(vec![Value::U32(u32::from('z'))])
    });
    for (_, value) in runs {
        assert_eq!(value, FunctionValue::Character('z'));
    }
}

#[test]
fn a_position_from_another_string_signals_and_retries_with_the_replacement() {
    // Offset 1 of "abc" is inside "é", so reading it signals; a
    // replacement inside the character signals again, and the start
    // reads 'é'.
    let artifacts = CompilerSession::compile_source(
        "positions.loko",
        "define function main() => <character>\n  \
             let s = \"é!\";\n  \
             s[position-at(\"abc\", 1)]\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut seen = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            assert_eq!(report.kind(), Some(TypeErrorKind::Range));
            assert_eq!(report.expected, "<string-position>");
            assert_eq!(use_value_types(condition), [ValueType::I64]);
            seen.push(report.value);
            Choice::UseValue(vec![Value::I64(if seen.len() == 1 { -5 } else { 0 })])
        });
        assert_eq!(
            call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
            FunctionValue::Character('é')
        );
        assert_eq!(seen, ["{<string-position> 1}", "-5"], "{policy:?}");
    }
}

#[test]
fn string_reads_decode_in_place_and_signal_where_they_must() {
    // Each read decodes the string's bytes in tape code, and a position
    // with no character falls back to the runtime, which returns a
    // default or signals; a `use-value` replacement is read again. In
    // "é!", offset 1 is inside `é` and 3 is the end.
    let cases: [(&str, &[i64], i64); 6] = [
        (
            "byte-offset(next-position(s, position-at(\"abc\", 1)))",
            &[0],
            2,
        ),
        (
            "byte-offset(previous-position(s, position-at(\"abc\", 1)))",
            &[3],
            2,
        ),
        (
            "byte-offset(previous-position(s, start-position(s)))",
            &[2],
            0,
        ),
        (
            "as(<integer>, element(s, end-position(s), default: 'd'))",
            &[],
            100,
        ),
        (
            "as(<integer>, element(s, position-at(\"abc\", 1), default: 'd'))",
            &[-1, 2],
            33,
        ),
        (
            "byte-offset(next-position(s, next-position(s, start-position(s))))",
            &[],
            3,
        ),
    ];
    for (expr, replacements, expected) in cases {
        let source =
            format!("define function main() => <integer>\n  let s = \"\u{e9}!\";\n  {expr}\nend;");
        let artifacts =
            CompilerSession::compile_source("reads.loko", &source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{expr}");
        for policy in lower::CodegenPolicy::ALL {
            let artifacts = artifacts.with_codegen_policy(*policy);
            let mut breaks = 0;
            let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
                let report = condition.type_error().expect("a type error");
                assert_eq!(report.kind(), Some(TypeErrorKind::Range), "{expr}");
                assert_eq!(report.expected, "<string-position>", "{expr}");
                let replacement = replacements[breaks];
                breaks += 1;
                Choice::UseValue(vec![Value::I64(replacement)])
            });
            assert_eq!(
                call_with_chooser(&artifacts, &mut chooser).expect("the read resumes"),
                FunctionValue::Integer(expected),
                "{expr} under {policy:?}"
            );
            assert_eq!(breaks, replacements.len(), "{expr} under {policy:?}");
        }
    }
}

#[test]
fn a_replaced_position_leaves_the_local_it_came_from() {
    // `p` is inside `é`, so reading it signals; the replacement is read
    // instead, but `p` itself still holds offset 1 afterwards.
    let artifacts = CompilerSession::compile_source(
        "local.loko",
        "define function main() => <integer>\n  \
             let s = \"\u{e9}!\";\n  \
             let p = position-at(\"abc\", 1);\n  \
             let c = s[p];\n  \
             byte-offset(p) * 1000 + as(<integer>, c)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut breaks = 0;
        let mut chooser = Scripted(|_: &UnhandledCondition<'_>| {
            breaks += 1;
            Choice::UseValue(vec![Value::I64(0)])
        });
        assert_eq!(
            call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
            FunctionValue::Integer(1000 + 0xE9),
            "{policy:?}"
        );
        assert_eq!(breaks, 1, "{policy:?}");
    }
}

#[test]
fn a_shared_decode_signals_where_each_read_would() {
    // `s[p]` and `next-position(s, p)` share one decode. Where `p` has a
    // character both answer from it; where it has none each still
    // signals, and each `use-value` replacement is read. In "é!", offset
    // 1 is inside `é` and 3 is the end.
    let cases: [(&str, &str, &[i64], i64); 3] = [
        ("start-position(s)", "s[p]", &[], 2000 + 0xE9),
        ("position-at(\"abc\", 1)", "s[p]", &[0, 0], 2000 + 0xE9),
        (
            "end-position(s)",
            "element(s, p, default: 'd')",
            &[0],
            2000 + i64::from(b'd'),
        ),
    ];
    for (position, read, replacements, expected) in cases {
        let source = format!(
            "define function main() => <integer>\n  let s = \"\u{e9}!\";\n  \
                 let p = {position};\n  let c = {read};\n  \
                 byte-offset(next-position(s, p)) * 1000 + as(<integer>, c)\nend;"
        );
        let artifacts =
            CompilerSession::compile_source("shared.loko", &source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{read} at {position}");
        for policy in lower::CodegenPolicy::ALL {
            let artifacts = artifacts.with_codegen_policy(*policy);
            let lowered = artifacts.dump_stage(DumpStage::Lowered);
            assert!(
                lowered.contains("keeps decode#0") && lowered.contains("uses decode#0"),
                "{read} at {position} under {policy:?}:\n{lowered}"
            );
            let mut breaks = 0;
            let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
                let report = condition.type_error().expect("a type error");
                assert_eq!(report.kind(), Some(TypeErrorKind::Range));
                breaks += 1;
                Choice::UseValue(vec![Value::I64(replacements[breaks - 1])])
            });
            assert_eq!(
                call_with_chooser(&artifacts, &mut chooser).expect("resumes"),
                FunctionValue::Integer(expected),
                "{read} at {position} under {policy:?}"
            );
            assert_eq!(
                breaks,
                replacements.len(),
                "{read} at {position} under {policy:?}"
            );
        }
    }
}

#[test]
fn a_position_written_between_reads_is_decoded_again() {
    let artifacts = CompilerSession::compile_source(
        "unshared.loko",
        "define function main() => <integer>\n  let s = \"ab\";\n  \
             let p = start-position(s);\n  let c = s[p];\n  p := next-position(s, p);\n  \
             byte-offset(next-position(s, p)) * 1000 + as(<integer>, c)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let lowered = artifacts.dump_stage(DumpStage::Lowered);
    // The first `next-position` shares the read's decode; the second, after
    // `p` changed, decodes on its own.
    assert_eq!(lowered.matches("uses decode#").count(), 1, "{lowered}");
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| panic!("no read signals"));
    assert_eq!(
        call_with_chooser(&artifacts, &mut chooser).expect("runs"),
        FunctionValue::Integer(2000 + i64::from(b'a'))
    );
}

#[test]
fn string_reads_agree_with_the_runtime_at_every_position() {
    // A read is made at an offset inside `é`, which signals; the
    // `use-value` replacement is the position under test, decoded in
    // tape code. Where the runtime's rules accept it, the read answers
    // for it; where they reject it, it signals again and a known-good
    // replacement answers. Each read's rules are restated here from
    // `interloko_runtime::text`, so the decode must agree with them.
    const TEXT: &str = "a\u{e9}\u{20ac}\u{1f600}";
    let len = TEXT.len() as i64;
    let boundary =
        |p: i64| usize::try_from(p).is_ok_and(|at| at <= TEXT.len() && TEXT.is_char_boundary(at));
    let char_at = |p: i64| {
        TEXT[p as usize..]
            .chars()
            .next()
            .map(|c| u32::from(c) as i64)
    };
    // (expression, the runtime's answer for p or None to reject, fallback, its answer)
    type Rule = fn(i64, &dyn Fn(i64) -> bool, &dyn Fn(i64) -> Option<i64>, i64) -> Option<i64>;
    let reads: [(&str, Rule, i64); 4] = [
        (
            "as(<integer>, s[p])",
            |p, boundary, char_at, len| (boundary(p) && p < len).then(|| char_at(p)).flatten(),
            0,
        ),
        (
            "as(<integer>, element(s, p, default: 'd'))",
            |p, boundary, char_at, len| {
                if p >= len {
                    Some(i64::from(b'd'))
                } else {
                    (boundary(p) && p < len).then(|| char_at(p)).flatten()
                }
            },
            0,
        ),
        (
            "byte-offset(next-position(s, p))",
            |p, boundary, char_at, len| {
                (boundary(p) && p < len)
                    .then(|| char_at(p))
                    .flatten()
                    .map(|c| p + char::from_u32(c as u32).unwrap().len_utf8() as i64)
            },
            0,
        ),
        (
            "byte-offset(previous-position(s, p))",
            |p, boundary, _, _| {
                (boundary(p) && p > 0)
                    .then(|| TEXT[..p as usize].char_indices().next_back().unwrap().0 as i64)
            },
            1,
        ),
    ];
    let mut positions = vec![i64::MIN, -1, 1 << 44, i64::MAX];
    positions.extend(0..=len + 1);
    for (expr, rule, fallback) in reads {
        let source = format!(
            "define function main() => <integer>\n  let s = \"{TEXT}\";\n  \
                 let p = position-at(\"abcdefgh\", 2);\n  {expr}\nend;"
        );
        let artifacts =
            CompilerSession::compile_source("agree.loko", &source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{expr}");
        for policy in lower::CodegenPolicy::ALL {
            let artifacts = artifacts.with_codegen_policy(*policy);
            for &p in &positions {
                let answer = rule(p, &boundary, &char_at, len);
                let mut breaks = 0;
                let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
                    let report = condition.type_error().expect("a type error");
                    assert_eq!(report.kind(), Some(TypeErrorKind::Range));
                    breaks += 1;
                    Choice::UseValue(vec![Value::I64(if breaks == 1 { p } else { fallback })])
                });
                let value = call_with_chooser(&artifacts, &mut chooser).expect("resumes");
                let expected = answer
                    .or_else(|| rule(fallback, &boundary, &char_at, len))
                    .expect("the fallback is accepted");
                assert_eq!(
                    (value, breaks),
                    (
                        FunctionValue::Integer(expected),
                        if answer.is_some() { 1 } else { 2 }
                    ),
                    "{expr} at {p} under {policy:?}"
                );
            }
        }
    }
}

#[test]
fn a_failed_unboxing_to_a_character_checks_its_replacement() {
    let artifacts = CompilerSession::compile_source(
        "unbox.loko",
        "define function take(x :: <object>) => <character>\n  as(<character>, x)\nend;\n\
             define function main() => <character>\n  take(7)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut values = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            let report = condition.type_error().expect("a type error");
            values.push(report.value);
            assert_eq!(use_value_types(condition), [ValueType::U32]);
            Choice::UseValue(vec![Value::U32(if values.len() == 1 {
                0x11_0000
            } else {
                u32::from('k')
            })])
        });
        assert_eq!(
            call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
            FunctionValue::Character('k')
        );
        // The first replacement is not a scalar value, so the unboxing
        // signals again for it.
        assert_eq!(values.len(), 2, "{policy:?}");
        assert_eq!(values[0], "7");
    }
}

#[test]
fn a_failed_unboxing_to_a_position_checks_its_replacement() {
    // A replacement no string can have would make a position that
    // cannot be boxed, so the unboxing signals again for it.
    let artifacts = CompilerSession::compile_source(
        "unbox.loko",
        "define function take(x :: <object>) => <string-position>\n  \
             as(<string-position>, x)\nend;\n\
             define function keep(x :: <object>) => <object>\n  x\nend;\n\
             define function main() => <integer>\n  \
             byte-offset(as(<string-position>, keep(take(7))))\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut breaks = 0;
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            breaks += 1;
            assert_eq!(use_value_types(condition), [ValueType::I64]);
            Choice::UseValue(vec![Value::I64(if breaks == 1 { -1 } else { 2 })])
        });
        assert_eq!(
            call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
            FunctionValue::Integer(2)
        );
        assert_eq!(breaks, 2, "{policy:?}");
    }
}

#[test]
fn a_send_without_a_method_resumes_with_a_checked_character() {
    let artifacts = CompilerSession::compile_source(
        "send.loko",
        "define generic pick(x) => <character>;\n\
             define method pick(x :: <integer>) => <character>\n  'i'\nend;\n\
             define function main() => <character>\n  pick(#t)\nend;",
        RuntimeMode::CompileOnly,
    );
    assert!(
        artifacts
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code == DiagnosticCode::TypingDispatchNoApplicableMethod),
        "{:?}",
        artifacts.diagnostics
    );
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut breaks = 0;
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            breaks += 1;
            if breaks == 2 {
                let report = condition.type_error().expect("a type error");
                assert_eq!(report.kind(), Some(TypeErrorKind::Entry));
                assert_eq!(report.value, "55296");
            }
            let types = use_value_types(condition);
            match breaks {
                // A replacement that is not a scalar value is refused.
                1 => Choice::UseValue(
                    types
                        .iter()
                        .map(|ty| match ty {
                            ValueType::U32 => Value::U32(0xD800),
                            _ => Value::Bool(true),
                        })
                        .collect(),
                ),
                _ => Choice::UseValue(
                    types
                        .iter()
                        .map(|ty| match ty {
                            ValueType::U32 => Value::U32(u32::from('r')),
                            _ => Value::Bool(true),
                        })
                        .collect(),
                ),
            }
        });
        let result = call_with_chooser(&artifacts, &mut chooser);
        assert!(
            matches!(result, Ok(FunctionValue::Character('r'))),
            "{policy:?}: {result:?}"
        );
        // The surrogate signalled a type error of its own.
        assert_eq!(breaks, 2, "{policy:?}");
    }
}

#[test]
fn a_failed_send_whose_result_is_a_known_callable_returns_it() {
    // `pick`'s result is inferred from its method as `grow` itself, so
    // callers apply it with `grow`'s signature and trust its `<circle>`
    // result. No check of a closure could establish that, so the
    // restart takes no value and the dispatcher returns `grow`.
    let artifacts = CompilerSession::compile_source(
        "known.loko",
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 3;\nend;\n\
             define class <square> (<shape>)\nend;\n\
             define function grow(c :: <circle>) => <circle>\n  \
             make(<circle>, radius: c.radius + 1)\nend;\n\
             define generic pick(s :: <shape>);\n\
             define method pick(c :: <circle>)\n  grow\nend;\n\
             define function main() => <integer>\n  \
             let f = pick(make(<square>));\n  (f)(make(<circle>)).radius\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(
        artifacts.diagnostics.len(),
        1,
        "{:?}",
        artifacts.diagnostics
    );
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            assert!(condition.no_applicable_method().is_some());
            assert!(condition.restarts.iter().any(|restart| matches!(
                restart,
                OfferedRestart::UseValue { types } if types.is_empty()
            )));
            Choice::UseValue(Vec::new())
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
        assert_eq!(value, FunctionValue::Integer(4), "{policy:?}");
    }
}

#[test]
fn a_failed_send_the_program_signals_again_is_an_ordinary_condition() {
    // A handler that signals the condition it caught makes it the
    // program's: its `use-value` is what that `signal` returns.
    let artifacts = CompilerSession::compile_source(
        "again.loko",
        "define class <thing> (<object>)\nend;\n\
             define generic poke(t :: <thing>) => <integer>;\n\
             define function main() => <integer>\n  \
             handle poke(make(<thing>)) with restart e :: <no-applicable-method> \
             signal(e) + 1 end\nend;",
        RuntimeMode::RunMain,
    );
    assert_eq!(
        artifacts.runtime_result.as_ref().expect("main ran").code(),
        Some(DiagnosticCode::RuntimeUnhandledCondition)
    );
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        assert!(!condition.failed_check);
        assert_eq!(condition.no_applicable_method(), None);
        assert!(
            condition
                .runtime
                .no_applicable_method_report(condition.condition)
                .is_some()
        );
        Choice::UseValue(vec![Value::I64(5)])
    });
    assert_eq!(
        call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes"),
        FunctionValue::Integer(6)
    );
}

#[test]
fn a_failed_send_retries_its_sender_after_an_edit_installs() {
    // While `pick` waits, a unit that adds `<square>` methods cannot
    // install: methods are part of the runtime layout, which every unit
    // of a run shares. An edit to `measure` that stops sending squares
    // installs, and retrying `measure`'s frame runs it. The new methods
    // serve the next run.
    let artifacts =
        CompilerSession::compile_source("sends.loko", NO_METHOD, RuntimeMode::CompileOnly);
    let with_method = CompilerSession::compile_source(
        "sends.loko",
        &format!(
            "{NO_METHOD}\ndefine method pick(s :: <square>) => <circle>\n  \
                 make(<circle>, radius: s.side)\nend;\n\
                 define method area(s :: <square>) => limited(<integer>, min: 0, max: 100)\n  \
                 s.side * s.side\nend;"
        ),
        RuntimeMode::CompileOnly,
    );
    assert_eq!(with_method.diagnostics, Vec::new());
    let edited = CompilerSession::compile_source(
        "sends.loko",
        &NO_METHOD.replace(
            "pick(s).radius + area(s)",
            "if (instance?(s, <circle>)) pick(s).radius + area(s) else 1 end",
        ),
        RuntimeMode::CompileOnly,
    );
    assert_eq!(edited.diagnostics, Vec::new());
    for policy in lower::CodegenPolicy::ALL {
        let artifacts = artifacts.with_codegen_policy(*policy);
        let with_method = with_method.with_codegen_policy(*policy);
        let edited = edited.with_codegen_policy(*policy);
        let mut asked = 0;
        let mut refusals = Vec::new();
        let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
            asked += 1;
            refusals.push(condition.refused.cloned());
            assert!(condition.no_applicable_method().is_some());
            match asked {
                1 => Choice::Install(with_method.code_unit().expect("tape")),
                2 => Choice::Install(edited.code_unit().expect("tape")),
                3 => {
                    let measure = condition
                        .frames
                        .iter()
                        .find(|frame| {
                            frame.code.definition
                                == Some(interloko_runtime::code::Definition::Function(
                                    "measure".into(),
                                ))
                        })
                        .expect("measure waits");
                    assert!(measure.code.superseded);
                    Choice::Retry {
                        frame: measure.frame.activation.clone(),
                    }
                }
                _ => Choice::Unhandled,
            }
        });
        let value = call_with_chooser(&artifacts, &mut chooser).expect("the retry returns");
        assert_eq!(value, FunctionValue::Integer(6), "{policy:?}");
        assert_eq!(
            refusals,
            vec![
                None,
                Some(driver::LinkError::Mismatch(
                    interloko_runtime::code::CodeMismatch::Layout
                )),
                None,
            ],
            "{policy:?}"
        );
        // A new run starts from the code with the method.
        let rerun = with_method
            .call_function("main", &[], None)
            .expect("the new method applies");
        assert_eq!(rerun.value, FunctionValue::Integer(11), "{policy:?}");
    }
}

/// `byte` takes and `low` returns a `limited(<integer>, ...)`; `main`
/// passes `feed`'s argument on, so typing cannot prove the checks.
const LIMITED: &str = "define function byte(n :: limited(<integer>, min: 0, max: 255)) => <integer>\n  n\nend;\n\
         define function low(n :: <integer>) => limited(<integer>, max: 9)\n  n\nend;\n\
         define generic send(n :: limited(<integer>, min: 0));\n\
         define method send(n :: <integer>)\n  n\nend;\n\
         define class <holder> (<object>)\n  slot level :: limited(<integer>, min: 1, max: 3), init-value: 1;\nend;\n\
         define function main() => <integer>\n  feed(300)\nend;";

/// The `<type-error>` reports of running `source`'s `main` under
/// `policy`, with the `<integer>`s `replacements` supplied in turn by
/// `use-value`, and the value `main` returns.
fn run_limited(
    artifacts: &SessionArtifacts,
    policy: lower::CodegenPolicy,
    replacements: &[i64],
) -> (Vec<runtime::TypeErrorReport>, FunctionValue) {
    let artifacts = artifacts.with_codegen_policy(policy);
    let mut reports = Vec::new();
    let mut replacements = replacements.iter().copied();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        reports.push(condition.type_error().expect("a type error"));
        let replacement = replacements.next().expect("a replacement for each signal");
        Choice::UseValue(vec![Value::I64(replacement)])
    });
    let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
    (reports, value)
}

#[test]
fn limited_checks_resume_with_a_replacement_they_check_again() {
    // Each use passes `feed`'s 300 where a limited type is expected: the
    // caller checks an argument, a binding, a send, a slot value and a
    // slot write, and `low` checks its result. The first replacement is
    // out of range too, so the same check signals again with it; the
    // second, 2, passes.
    let byte = "limited(<integer>, min: 0, max: 255)";
    let level = "limited(<integer>, min: 1, max: 3)";
    let uses = [
        ("byte(x)", byte, "feed", "300", -7),
        (
            "let y :: limited(<integer>, min: 0, max: 255) = x;\n  y",
            byte,
            "feed",
            "300",
            -7,
        ),
        (
            "send(x - 400)",
            "limited(<integer>, min: 0)",
            "feed",
            "-100",
            -7,
        ),
        ("make(<holder>, level: x).level", level, "feed", "300", -7),
        (
            "let h = make(<holder>);\n  h.level := x",
            level,
            "feed",
            "300",
            -7,
        ),
        ("low(x)", "limited(<integer>, max: 9)", "low", "300", 1000),
    ];
    for (body, expected, owner, value, bad) in uses {
        let source =
            format!("{LIMITED}\ndefine function feed(x :: <integer>) => <integer>\n  {body}\nend;");
        let artifacts =
            CompilerSession::compile_source("limited.loko", &source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{body}");
        let owner = function_definition(&artifacts, owner);
        let decision = artifacts
            .typing
            .decisions()
            .find(|decision| {
                decision.owner == owner
                    && decision.check == typing::TypingCheck::Range
                    && decision.verdict == typing::TypingVerdict::Checked
            })
            .unwrap_or_else(|| panic!("{body}: a checked range decision"));
        let site = typing_decision_object_id(decision);
        for policy in lower::CodegenPolicy::ALL {
            let (reports, result) = run_limited(&artifacts, *policy, &[bad, 2]);
            assert_eq!(result, FunctionValue::Integer(2), "{body} {policy:?}");
            let bad = bad.to_string();
            let shown = reports
                .iter()
                .map(|report| {
                    (
                        report.code.as_str(),
                        report.value.as_str(),
                        report.expected.as_str(),
                        report.site.as_str(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                shown,
                [
                    ("type-error.range", value, expected, site.as_str()),
                    ("type-error.range", bad.as_str(), expected, site.as_str()),
                ],
                "{body} {policy:?}"
            );
        }
    }
}

#[test]
fn each_class_setter_checks_its_own_slot_range() {
    // Classes that declare a slot of one name share its setter generic,
    // whose send checks a range only if every such slot declares it; each
    // class's setter method checks what the send did not, and a send's
    // result is only known to be in the hull of the slots' ranges.
    let digit =
        "define function digit(n :: limited(<integer>, min: 0, max: 9)) => <integer>\n  n\nend;\n";
    let knob = |range: &str| {
        format!("define class <knob> (<object>)\n  slot level :: {range}, init-value: 1;\nend;\n")
    };
    let dial = "define class <dial> (<object>)\n  slot level :: limited(<integer>, min: 1, max: 3), init-value: 1;\nend;\n";
    let user_generic = "define generic level-setter(v :: <integer>, o);\n";
    let wide = "limited(<integer>, min: 0, max: 1000)";
    let cases = [
        // The dial's setter refuses 100, in either class order and with
        // the user's own setter generic.
        (
            format!("{}{dial}", knob("<integer>")),
            "let d = make(<dial>);\n  let w = level-setter(100, d);\n  digit(d.level)",
            "100",
        ),
        (
            format!("{dial}{}", knob("<integer>")),
            "let d = make(<dial>);\n  let w = level-setter(100, d);\n  digit(d.level)",
            "100",
        ),
        (
            format!("{user_generic}{dial}"),
            "let d = make(<dial>);\n  let w = level-setter(100, d);\n  digit(d.level)",
            "100",
        ),
        // The knob takes 500, which `digit` then refuses: the send's
        // result is not in the dial's range.
        (
            format!("{dial}{}", knob(wide)),
            "let k = make(<knob>);\n  let w = k.level := 500;\n  digit(w)",
            "500",
        ),
        (
            format!("{}{dial}", knob(wide)),
            "let k = make(<knob>);\n  let w = level-setter(500, k);\n  digit(w)",
            "500",
        ),
    ];
    for (classes, body, refused) in cases {
        let source = format!("{digit}{classes}define function main() => <integer>\n  {body}\nend;");
        let artifacts =
            CompilerSession::compile_source("setters.loko", &source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{source}");
        for policy in lower::CodegenPolicy::ALL {
            let (reports, value) = run_limited(&artifacts, *policy, &[2]);
            assert_eq!(value, FunctionValue::Integer(2), "{source} {policy:?}");
            let values = reports
                .iter()
                .map(|report| report.value.as_str())
                .collect::<Vec<_>>();
            assert_eq!(values, [refused], "{source} {policy:?}");
        }
    }
}

#[test]
fn indirect_and_host_calls_check_limited_parameters_too() {
    // A callable value's caller cannot see `byte`'s range, so `byte`'s
    // indirect entry checks it, and so does a closure's. Applying a
    // known generic sends, which checks the range at the call, where no
    // typing decision classifies it.
    for (call, (form, owner), value) in [
        ("(byte)(x)", ("typing", "byte"), "300"),
        (
            "let f :: <callable> = byte;\n  f(x) + 0",
            ("typing", "byte"),
            "300",
        ),
        (
            "(method (n :: limited(<integer>, max: 9)) n end)(x) + 0",
            ("typing", "feed"),
            "300",
        ),
        ("(send)(x - 400)", ("check", "feed"), "-100"),
    ] {
        let source =
            format!("{LIMITED}\ndefine function feed(x :: <integer>) => <integer>\n  {call}\nend;");
        let artifacts =
            CompilerSession::compile_source("limited.loko", &source, RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new(), "{call}");
        let separator = if form == "typing" { ':' } else { '@' };
        let site = format!(
            "{form}:{}{separator}",
            function_definition(&artifacts, owner)
        );
        for policy in lower::CodegenPolicy::ALL {
            let (reports, result) = run_limited(&artifacts, *policy, &[5]);
            assert_eq!(result, FunctionValue::Integer(5), "{call} {policy:?}");
            let [report] = reports.as_slice() else {
                panic!("{call} {policy:?}: {reports:?}");
            };
            assert_eq!(
                (report.code.as_str(), report.value.as_str()),
                ("type-error.range", value),
                "{call} {policy:?}"
            );
            assert!(report.site.starts_with(&site), "{call}: {}", report.site);
        }
    }
    let source = format!("{LIMITED}\ndefine function feed(x :: <integer>) => <integer>\n  x\nend;");
    let artifacts =
        CompilerSession::compile_source("limited.loko", &source, RuntimeMode::CompileOnly);
    // The host's entry checks the range as a Loko caller would.
    let refused = artifacts
        .call_function("byte", &[FunctionValue::Integer(256)], None)
        .expect_err("256 is out of range");
    assert!(
        matches!(
            &refused,
            FunctionCallError::ArgumentOutOfRange { index: 0, value: 256, expected, .. }
                if expected == "limited(<integer>, min: 0, max: 255)"
        ),
        "{refused:?}"
    );
    assert_eq!(
        artifacts
            .call_function("byte", &[FunctionValue::Integer(255)], None)
            .expect("255 is in range")
            .value,
        FunctionValue::Integer(255)
    );
}

#[test]
fn host_calls_check_union_parameters_and_report_union_results() {
    let source = "define function pick(x :: type-union(<string>, singleton(#f), singleton(3))) \
             => false-or(<integer>)\n  if (x) 1 else #f end\nend;";
    let artifacts = CompilerSession::compile_source("union.loko", source, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let call = |argument| artifacts.call_function("pick", &[argument], None);
    // The body assumes the union, so the host's entry checks it.
    for refused in [FunctionValue::Integer(4), FunctionValue::Boolean(true)] {
        let error = call(refused.clone()).expect_err("not one of the union's values");
        assert!(
            matches!(
                &error,
                FunctionCallError::ArgumentTypeMismatch { index: 0, expected, .. }
                    if expected == "type-union(<string>, singleton(#f), singleton(3))"
            ),
            "{refused:?}: {error:?}"
        );
    }
    for (argument, result) in [
        (FunctionValue::Integer(3), FunctionValue::Integer(1)),
        (FunctionValue::String("s".into()), FunctionValue::Integer(1)),
        (FunctionValue::Boolean(false), FunctionValue::Boolean(false)),
    ] {
        assert_eq!(
            call(argument.clone())
                .expect("one of the union's values")
                .value,
            result,
            "{argument:?}"
        );
    }
}

#[test]
fn chooser_sees_the_suspended_signal_and_resumes_it_with_use_value() {
    let artifacts =
        CompilerSession::compile_source("sample.loko", UNHANDLED_SAMPLE, RuntimeMode::CompileOnly);
    let mut seen = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        let class = condition
            .runtime
            .layout()
            .class(condition.class)
            .map(|class| class.name.clone());
        let handler_frame = condition.restarts.iter().find_map(|restart| match restart {
            OfferedRestart::Handler {
                descriptor,
                activation,
                ..
            } => Some((
                descriptor.name.clone(),
                condition
                    .frames
                    .iter()
                    .position(|frame| frame.frame.activation == **activation),
            )),
            _ => None,
        });
        let use_value = condition.restarts.iter().find_map(|restart| match restart {
            OfferedRestart::UseValue { types } => Some(types.to_vec()),
            _ => None,
        });
        seen.push((
            class,
            condition.frames.len(),
            handler_frame,
            use_value,
            matches!(condition.restarts.last(), Some(OfferedRestart::Abort)),
        ));
        Choice::UseValue(vec![Value::F64(0.25)])
    });
    let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
    assert_eq!(value, FunctionValue::Float(1.25));
    assert_eq!(
        seen,
        vec![(
            Some("<bad-sample>".into()),
            3,
            Some(("skip-pixel".into(), Some(1))),
            Some(vec![execution_tape::program::ValueType::F64]),
            true,
        )]
    );
}

#[test]
fn chooser_invokes_a_program_defined_restart_that_did_not_apply() {
    let artifacts =
        CompilerSession::compile_source("sample.loko", UNHANDLED_SAMPLE, RuntimeMode::CompileOnly);
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        condition
            .restarts
            .iter()
            .find_map(|restart| match restart {
                OfferedRestart::Handler { token, .. } => Some(Choice::Restart {
                    token: *token,
                    arguments: Vec::new(),
                }),
                _ => None,
            })
            .unwrap_or(Choice::Unhandled)
    });
    let value = call_with_chooser(&artifacts, &mut chooser).expect("skip-pixel recovers");
    assert_eq!(value, FunctionValue::Float(1.5));
}

#[test]
fn chooser_aborts_or_reports_and_bad_choices_fail_the_run() {
    let artifacts =
        CompilerSession::compile_source("sample.loko", UNHANDLED_SAMPLE, RuntimeMode::CompileOnly);
    let mut abort = Scripted(|_: &UnhandledCondition<'_>| Choice::Abort);
    assert!(matches!(
        call_with_chooser(&artifacts, &mut abort),
        Err(FunctionCallError::Aborted { .. })
    ));
    let mut report = ReportUnhandled;
    assert!(matches!(
        call_with_chooser(&artifacts, &mut report),
        Err(FunctionCallError::UnhandledCondition { class, .. }) if class == "<bad-sample>"
    ));
    let mut wrong_type =
        Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(1)]));
    assert!(matches!(
        call_with_chooser(&artifacts, &mut wrong_type),
        Err(FunctionCallError::Trap { .. })
    ));
}

#[derive(Default)]
struct CleanupLog(Vec<i64>);

impl HostFunctionHandler for CleanupLog {
    fn call(
        &mut self,
        _function: &sem::HostFunction,
        arguments: &[FunctionValue],
    ) -> Result<FunctionValue, HostFunctionFailure> {
        let [FunctionValue::Integer(value)] = arguments else {
            return Err(HostFunctionFailure::new("expected one integer"));
        };
        self.0.push(*value);
        Ok(FunctionValue::Integer(*value))
    }
}

#[test]
fn abort_unwinds_through_cleanups_after_the_chooser_decides() {
    let mut registry = sem::HostMetaRegistry::new();
    registry.add_function(sem::HostFunction::new(
        "note",
        alloc::vec![sem::HostValueKind::Integer],
        sem::HostValueKind::Integer,
    ));
    let artifacts = CompilerSession::compile_source_with_host_registry(
        "abort.loko",
        "define class <stop> (<object>)\nend;\n\
             define function inner() => <integer>\n  block ()\n    signal(make(<stop>))\n  cleanup\n    note(1)\n  end\nend;\n\
             define function main() => <integer>\n  block ()\n    inner() + 1\n  cleanup\n    note(2)\n  end\nend;",
        RuntimeMode::CompileOnly,
        &registry,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut log = CleanupLog::default();
    let mut cleanups_before_choice = None;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        cleanups_before_choice = Some(condition.frames.len());
        Choice::Abort
    });
    let result = artifacts.call_function_with(
        "main",
        &[],
        None,
        CallServices {
            host_functions: Some(&mut log),
            chooser: Some(&mut chooser),
        },
    );
    assert!(matches!(result, Err(FunctionCallError::Aborted { .. })));
    assert_eq!(
        cleanups_before_choice,
        Some(2),
        "both frames were live at the choice"
    );
    assert_eq!(
        log.0,
        vec![1, 2],
        "cleanups ran innermost first on the way out"
    );
}

const HOT_SWAP: &str = "define class <bad-sample> (<object>)\n  slot value :: <double-float>;\nend;\n\
         define class <skip-pixel> (<object>)\nend;\n\
         define class <sphere> (<object>)\n  slot radius :: <double-float>;\nend;\n\
         define function check-sample(value :: <double-float>) => <double-float>\n  if (value < 0.0) signal(make(<bad-sample>, value: value)) else value end\nend;\n\
         define generic shade(s :: <sphere>, distance :: <double-float>) => <double-float>;\n\
         define method shade(s :: <sphere>, distance :: <double-float>) => <double-float>\n  check-sample(1.0 - distance / s.radius)\nend;\n\
         define function pixel(s :: <sphere>, x :: <double-float>) => <double-float>\n  handle shade(s, x) with restart <skip-pixel> 0.0 end\nend;\n\
         define function render(s :: <sphere>) => <double-float>\n  pixel(s, 0.5) + pixel(s, 1.5) + pixel(s, 2.0)\nend;\n\
         define function main() => <double-float>\n  render(make(<sphere>, radius: 1.0))\nend;";

/// `HOT_SWAP` with `shade` fixed to clamp at black, and `render` changed
/// so that a frame finishing on the old code is visible in the result.
fn hot_swap_fixed() -> String {
    HOT_SWAP
        .replace(
            "check-sample(1.0 - distance / s.radius)",
            "check-sample(max(0.0, 1.0 - distance / s.radius))",
        )
        .replace("pixel(s, 2.0)\n", "pixel(s, 2.0) + 100.0\n")
}

fn hot_swap_artifacts() -> (SessionArtifacts, SessionArtifacts) {
    let broken = CompilerSession::compile_source("shader.loko", HOT_SWAP, RuntimeMode::CompileOnly);
    let fixed =
        CompilerSession::compile_source("shader.loko", &hot_swap_fixed(), RuntimeMode::CompileOnly);
    assert_eq!(broken.diagnostics, Vec::new());
    assert_eq!(fixed.diagnostics, Vec::new());
    (broken, fixed)
}

/// Names a frame by its unit's function name, for assertions.
fn frame_name(
    artifacts: &[&SessionArtifacts],
    frame: &interloko_runtime::chooser::FrameSnapshot,
) -> String {
    let func = frame.code.func.func;
    artifacts
        .iter()
        .find_map(|artifacts| {
            let program = artifacts.tape.as_ref()?.program().program();
            program.function_name(func).map(String::from)
        })
        .unwrap_or_else(|| format!("f{func}"))
}

/// Installs the fixed shader while the signal is suspended, then retries
/// the `shade` frame.
struct HotSwap<'a> {
    fixed: &'a SessionArtifacts,
    asked: usize,
    superseded: Vec<(String, bool, bool)>,
}

impl ConditionChooser for HotSwap<'_> {
    fn choose(&mut self, condition: &UnhandledCondition<'_>) -> Choice {
        self.asked += 1;
        assert!(
            condition.refused.is_none(),
            "install refused: {:?}",
            condition.refused
        );
        match self.asked {
            1 => Choice::Install(self.fixed.code_unit().expect("fixed shader has tape")),
            2 => {
                self.superseded = condition
                    .frames
                    .iter()
                    .map(|frame| {
                        (
                            frame_name(&[self.fixed], frame),
                            frame.code.superseded,
                            frame.code.is_retryable(),
                        )
                    })
                    .collect();
                let shade = condition
                    .frames
                    .iter()
                    .find(|frame| {
                        matches!(
                            frame.code.definition,
                            Some(interloko_runtime::code::Definition::Method(_))
                        )
                    })
                    .expect("the shade method is suspended");
                Choice::Retry {
                    frame: shade.frame.activation.clone(),
                }
            }
            // The fixed method never signals; asking again means a send
            // reached superseded code.
            _ => Choice::Unhandled,
        }
    }
}

#[test]
fn new_checks_and_exits_elsewhere_leave_suspended_code_unchanged() {
    // Each function numbers its own `<type-error>` sites, and the
    // signatures and tags they use are declared in a fixed order ahead
    // of the program's own exit tags, so adding checks to `main`, which
    // comes first, and an exit procedure leaves `pause` and `measure`
    // the same bytecode: their frames run code nothing superseded.
    let source = |main: &str, tail: &str| {
        format!(
            "define class <oops> (<object>)\nend;\n\
                 define function main() => <integer>\n  {main}\nend;\n\
                 define function pause(n :: <integer>) => <integer>\n  signal(make(<oops>))\nend;\n\
                 define function measure(n :: <integer>) => <integer>\n  pause(n) + n\nend;\n{tail}"
        )
    };
    let compile = |main: &str, tail: &str| {
        let artifacts = CompilerSession::compile_source(
            "checks.loko",
            &source(main, tail),
            RuntimeMode::CompileOnly,
        );
        assert_eq!(artifacts.diagnostics, Vec::new());
        artifacts
    };
    let before = compile("measure(1)", "");
    // The edit also adds an exit procedure that escapes its block, which
    // declares a new exit tag.
    let after = compile(
        "measure(1) + as(<integer>, as(<object>, 2))",
        "define function make-exit() => <callable>\n  block (out)\n    out\n  end\nend;",
    );
    let mut asked = 0;
    let mut superseded = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        if asked == 1 {
            return Choice::Install(after.code_unit().expect("tape"));
        }
        superseded = condition
            .frames
            .iter()
            .map(|frame| (frame_name(&[&after], frame), frame.code.superseded))
            .collect();
        Choice::UseValue(vec![Value::I64(0)])
    });
    let value = call_with_chooser(&before, &mut chooser).expect("use-value resumes");
    assert_eq!(value, FunctionValue::Integer(1));
    assert_eq!(
        superseded,
        vec![
            ("pause".into(), false),
            ("measure".into(), false),
            ("main".into(), true),
        ]
    );
}

#[test]
fn a_new_signal_elsewhere_leaves_dispatchers_unchanged() {
    // A dispatcher signals `<no-applicable-method>` through a request
    // with a fixed signature and resumes through a fixed condition tag,
    // so an edit to `main` that signals with a new result shape, whose
    // tag is declared in first-use order, leaves `round?#dispatch` the
    // same bytecode: a frame waiting in it is not superseded.
    let source = |main: &str| {
        format!(
            "define class <oops> (<object>)\nend;\n\
                 define class <shape> (<object>)\nend;\n\
                 define class <circle> (<shape>)\nend;\n\
                 define generic round?(s :: <shape>) => <boolean>;\n\
                 define method round?(c :: <circle>) => <boolean>\n  #t\nend;\n\
                 define function main() => <integer>\n  {main}\nend;\n"
        )
    };
    let compile = |main: &str| {
        let artifacts =
            CompilerSession::compile_source("sends.loko", &source(main), RuntimeMode::CompileOnly);
        assert_eq!(artifacts.diagnostics, Vec::new());
        artifacts.code_unit().expect("tape")
    };
    let before = compile("if (round?(make(<circle>))) 1 else 0 end");
    let after = compile(
        "let (a :: <integer>, b :: <integer>) = signal(make(<oops>));\n  \
             if (round?(make(<circle>))) a else b end",
    );
    let bytecode = |code: &CodeUnit, definition: &interloko_runtime::code::Definition| {
        let func = code.function(definition).expect("function");
        code.program
            .function(func)
            .expect("function")
            .bytecode()
            .to_vec()
    };
    let round = interloko_runtime::code::Definition::Generic(sem::GenericFunctionId(0));
    assert!(after.control.conditions.len() > before.control.conditions.len());
    assert_eq!(bytecode(&before, &round), bytecode(&after, &round));
}

#[test]
fn hot_swap_retries_a_suspended_frame_with_its_edited_method() {
    let (broken, fixed) = hot_swap_artifacts();
    let mut chooser = HotSwap {
        fixed: &fixed,
        asked: 0,
        superseded: Vec::new(),
    };
    let value = call_with_chooser(&broken, &mut chooser).expect("retry recovers");

    // 0.5 from the first pixel, 0.0 from the retried shade and 0.0 from
    // the third pixel, whose old `pixel` frame sent `shade` to the new
    // method. The old `render` frame finished on its old code: no 100.0.
    assert_eq!(value, FunctionValue::Float(0.5));
    assert_eq!(chooser.asked, 2);
    assert_eq!(
        chooser.superseded,
        vec![
            ("check-sample".into(), false, true),
            ("shade#method0".into(), true, true),
            ("shade#dispatch".into(), false, false),
            ("pixel".into(), false, true),
            ("render".into(), true, true),
            ("main".into(), false, true),
        ]
    );

    // A new call runs the new code from the start.
    let value = fixed
        .call_function("main", &[], None)
        .expect("fixed shader runs")
        .value;
    assert_eq!(value, FunctionValue::Float(100.5));
}

/// Runs `main` traced with `chooser`, returning its value, or `None` when
/// it failed, and the recording.
fn traced_with_chooser(
    artifacts: &SessionArtifacts,
    chooser: &mut dyn ConditionChooser,
) -> (Option<FunctionValue>, ExecutionTrace) {
    let result = artifacts.call_function_with(
        "main",
        &[],
        Some(ExecutionTraceDetail::Boundaries),
        CallServices {
            host_functions: None,
            chooser: Some(chooser),
        },
    );
    match result {
        Ok(outcome) => (
            Some(outcome.value),
            outcome.trace.expect("traced run keeps its trace"),
        ),
        Err(
            FunctionCallError::Aborted { trace }
            | FunctionCallError::UnhandledCondition { trace, .. }
            | FunctionCallError::Trap { trace, .. },
        ) => (None, trace.expect("traced run keeps its trace")),
        Err(error) => panic!("unexpected failure: {error}"),
    }
}

#[test]
fn runs_answered_by_the_chooser_record_and_replay() {
    let sample =
        CompilerSession::compile_source("sample.loko", UNHANDLED_SAMPLE, RuntimeMode::CompileOnly);
    let (broken, fixed) = hot_swap_artifacts();
    let restart = |condition: &UnhandledCondition<'_>| {
        condition
            .restarts
            .iter()
            .find_map(|restart| match restart {
                OfferedRestart::Handler { token, .. } => Some(Choice::Restart {
                    token: *token,
                    arguments: Vec::new(),
                }),
                _ => None,
            })
            .unwrap_or(Choice::Unhandled)
    };
    let mut use_value =
        Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::F64(0.25)]));
    let mut restart = Scripted(restart);
    let mut abort = Scripted(|_: &UnhandledCondition<'_>| Choice::Abort);
    let mut report = ReportUnhandled;
    let mut hot_swap = HotSwap {
        fixed: &fixed,
        asked: 0,
        superseded: Vec::new(),
    };
    let cases: [(&str, &SessionArtifacts, &mut dyn ConditionChooser, _); 5] = [
        (
            "use-value",
            &sample,
            &mut use_value,
            Some(FunctionValue::Float(1.25)),
        ),
        (
            "restart",
            &sample,
            &mut restart,
            Some(FunctionValue::Float(1.5)),
        ),
        ("abort", &sample, &mut abort, None),
        ("unhandled", &sample, &mut report, None),
        (
            "install and retry",
            &broken,
            &mut hot_swap,
            Some(FunctionValue::Float(0.5)),
        ),
    ];
    for (name, artifacts, chooser, expected) in cases {
        let (value, trace) = traced_with_chooser(artifacts, chooser);
        assert_eq!(value, expected, "{name}");
        let recording = trace.recording();
        assert_eq!(recording.status(), Ok(()), "{name}");
        assert!(
            recording.suspensions().len() > 0,
            "{name}: the unhandled signal was yielded and answered"
        );
        recording
            .replay()
            .unwrap_or_else(|error| panic!("{name} replays: {error:?}"));
    }
}

#[test]
fn a_condition_signalled_inside_a_guard_reaches_the_chooser() {
    // The guard signals <probe>, which nothing handles. The guard runs on
    // the signalling stack, so its signal suspends on top of every frame
    // and the chooser answers it like any other.
    let artifacts = CompilerSession::compile_source(
        "guard.loko",
        "define class <problem> (<object>)\nend;\n\
             define class <probe> (<object>)\nend;\n\
             define function risky() => <integer>\n  signal(make(<problem>))\nend;\n\
             define function main() => <integer>\n  handle risky() with restart <problem> when signal(make(<probe>)) = 0 => 1 end\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut seen = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        seen.push((
            condition
                .runtime
                .layout()
                .class(condition.class)
                .map(|class| class.name.clone()),
            condition
                .frames
                .iter()
                .map(|frame| frame.code.name.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
        ));
        Choice::UseValue(vec![Value::I64(0)])
    });
    let value = call_with_chooser(&artifacts, &mut chooser).expect("the guard accepts");
    assert_eq!(value, FunctionValue::Integer(1));
    assert_eq!(seen.len(), 1, "only the guard's signal is unhandled");
    let (class, frames) = &seen[0];
    assert_eq!(class.as_deref(), Some("<probe>"));
    assert_eq!(
        frames,
        &["closure#0", "risky", "main"],
        "the guard runs above the signaller, and nothing unwound"
    );
}

#[test]
fn a_guard_unwound_by_a_retry_ends_its_search() {
    // The guard's probe goes to the chooser, which retries `risky`: the
    // retry unwinds the guard into the signalling frame, ending its
    // search, and the new `risky` signals afresh. Its search must see the
    // guarded handler again rather than skip it as still guarding.
    let artifacts = CompilerSession::compile_source(
        "retry.loko",
        "define class <problem> (<object>)\nend;\n\
             define class <probe> (<object>)\nend;\n\
             define function risky() => <integer>\n  signal(make(<problem>))\nend;\n\
             define function main() => <integer>\n  handle\n    handle risky() with restart <problem> when signal(make(<probe>)) = 1 => 1 end\n  with restart <problem>\n    2\n  end\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut asked = 0;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        if asked > 1 {
            return Choice::UseValue(vec![Value::I64(1)]);
        }
        let risky = condition
            .frames
            .iter()
            .find(|frame| frame.code.name.as_deref() == Some("risky"))
            .expect("risky is suspended under the guard");
        Choice::Retry {
            frame: risky.frame.activation.clone(),
        }
    });
    let value = call_with_chooser(&artifacts, &mut chooser).expect("the guard accepts");
    assert_eq!(value, FunctionValue::Integer(1), "the guarded handler won");
    assert_eq!(asked, 2, "the retried signal ran the guard again");
}

#[test]
fn control_stats_count_signals_searches_and_unhandled_conditions() {
    // `main` establishes two handlers; the inner one is guarded. Its
    // guard signals a <probe> that nothing handles, the chooser answers
    // 0, so the guard declines and the outer handler applies.
    let artifacts = CompilerSession::compile_source(
        "stats.loko",
        "define class <problem> (<object>)\nend;\n\
             define class <probe> (<object>)\nend;\n\
             define function risky() => <integer>\n  signal(make(<problem>))\nend;\n\
             define function main() => <integer>\n  handle\n    handle risky() with restart <problem> when signal(make(<probe>)) = 1 => 1 end\n  with restart <problem>\n    2\n  end\nend;",
        RuntimeMode::CompileOnly,
    );
    assert_eq!(artifacts.diagnostics, Vec::new());
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut chooser = Scripted(|_: &UnhandledCondition<'_>| Choice::UseValue(vec![Value::I64(0)]));
    let outcome = driver::run(
        &mut vm,
        &tape.code,
        tape.main.expect("main"),
        &[],
        TurnOptions::default(),
        &mut chooser,
    )
    .expect("the outer handler recovers");
    assert_eq!(outcome.outputs, vec![Value::I64(2)]);
    assert_eq!(
        outcome.stats,
        interloko_runtime::control::ControlStats {
            bindings_pushed: 2,
            max_depth: 2,
            signals: 2,
            unhandled: 1,
            // The guarded handler, then the outer one; the guard's probe
            // was searched with both masked.
            bindings_searched: 4,
            sends: 0,
            send_cache_hits: 0,
            failed_sends: 0,
        }
    );
}

#[test]
fn control_stats_count_failed_sends() {
    // `pick` fails once and `area` once more after its replacement
    // passes; the dynamic sends that found no method are counted.
    let artifacts =
        CompilerSession::compile_source("sends.loko", NO_METHOD, RuntimeMode::CompileOnly)
            .with_codegen_policy(lower::CodegenPolicy::Off);
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut chooser =
        Scripted(
            |condition: &UnhandledCondition<'_>| match condition.no_applicable_method() {
                Some(report) if report.generic == "pick" => {
                    Choice::UseValue(vec![register_of_class(condition, "<circle>")])
                }
                _ => Choice::UseValue(vec![Value::I64(4)]),
            },
        );
    let outcome = driver::run(
        &mut vm,
        &tape.code,
        tape.main.expect("main"),
        &[],
        TurnOptions::default(),
        &mut chooser,
    )
    .expect("use-value resumes");
    assert_eq!(outcome.outputs, vec![Value::I64(14)]);
    let stats = outcome.stats;
    assert_eq!(stats.failed_sends, 2);
    assert_eq!(stats.signals, 2);
    assert_eq!(stats.unhandled, 2);
    assert!(stats.sends >= 2, "{stats:?}");
}

#[test]
fn restarts_established_by_old_code_catch_signals_from_new_code() {
    let (broken, _) = hot_swap_artifacts();
    // The edit makes shade signal for every ray; the old `pixel` frame's
    // `<skip-pixel>` handle site is offered and taken across units.
    let always_bad = CompilerSession::compile_source(
        "shader.loko",
        &HOT_SWAP.replace(
            "check-sample(1.0 - distance / s.radius)",
            "check-sample(0.0 - distance)",
        ),
        RuntimeMode::CompileOnly,
    );
    assert_eq!(always_bad.diagnostics, Vec::new());
    let mut asked = 0;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        if asked == 1 {
            return Choice::Install(always_bad.code_unit().expect("tape"));
        }
        if asked == 2 {
            let shade = condition
                .frames
                .iter()
                .find(|frame| frame.code.superseded)
                .expect("shade is superseded");
            return Choice::Retry {
                frame: shade.frame.activation.clone(),
            };
        }
        // The retried shade signals from the new unit; skip the pixel
        // through the handle site the old `pixel` frame established.
        condition
            .restarts
            .iter()
            .find_map(|restart| match restart {
                OfferedRestart::Handler { token, .. } => Some(Choice::Restart {
                    token: *token,
                    arguments: Vec::new(),
                }),
                _ => None,
            })
            .unwrap_or(Choice::Unhandled)
    });
    let value = call_with_chooser(&broken, &mut chooser).expect("skip-pixel recovers");
    // 0.5, then two pixels skipped through old handle sites.
    assert_eq!(value, FunctionValue::Float(0.5));
    assert_eq!(asked, 4);
}

/// A sealed `<shape>` that `side`'s cast relies on: past the
/// `instance?` test a `<shape>` can only be a `<square>`, so `proved`
/// drops the cast. `pause` signals `<oops>`, giving the chooser a
/// suspension in which to install an edit.
const SEALED_SWAP: &str = "define class <oops> (<object>)\nend;\n\
         define sealed abstract class <shape> (<object>)\nend;\n\
         define sealed class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define sealed class <square> (<shape>)\n  slot side :: <integer>;\nend;\n\
         define generic area(s :: <shape>) => <integer>;\n\
         define method area(c :: <circle>) => <integer>\n  c.radius * c.radius\nend;\n\
         define method area(s :: <square>) => <integer>\n  s.side * s.side\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define function side(s :: <shape>) => <integer>\n  \
         if (instance?(s, <circle>)) 0 else as(<square>, s).side end\nend;\n\
         define function main() => <integer>\n  \
         pause() + side(make(<square>, side: 3)) + area(make(<circle>, radius: 2))\nend;";

/// The refused install's assumption mismatch, if that is why.
fn broken_assumption(seen: &AcrossAnEdit) -> Option<&interloko_runtime::code::AssumptionMismatch> {
    match install_mismatch(seen) {
        Some(interloko_runtime::code::CodeMismatch::Assumption(mismatch)) => Some(mismatch),
        _ => None,
    }
}

#[test]
fn a_unit_records_the_closed_world_its_proved_code_relies_on() {
    let proved = compile_under(SEALED_SWAP, lower::CodegenPolicy::Proved);
    let labels = proved
        .code_unit()
        .expect("tape")
        .assumptions
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(
        labels.contains(
            &"sealed abstract class <shape> has exactly direct subclasses {<circle>, <square>}"
                .to_string()
        ),
        "{labels:?}"
    );
    // Code that ignores typing relies on nothing.
    let off = compile_under(SEALED_SWAP, lower::CodegenPolicy::Off);
    assert_eq!(off.code_unit().expect("tape").assumptions, Vec::new());
}

#[test]
fn install_refuses_a_subclass_that_breaks_a_sealed_assumption() {
    let old = compile_under(SEALED_SWAP, lower::CodegenPolicy::Proved);
    let new = compile_under(
        &SEALED_SWAP.replace(
            "define generic area",
            "define class <triangle> (<shape>)\nend;\ndefine generic area",
        ),
        lower::CodegenPolicy::Proved,
    );
    let seen = run_artifacts_across_an_edit(
        &old,
        &new,
        Then::Choose(Choice::UseValue(vec![Value::I64(0)])),
    );
    let mismatch = broken_assumption(&seen).expect("an assumption mismatch");
    assert_eq!(
        mismatch.to_string(),
        "running code assumes sealed abstract class <shape> has exactly direct subclasses \
             {<circle>, <square>}, but the new code has sealed abstract class <shape> has exactly \
             direct subclasses {<circle>, <square>, <triangle>}"
    );
    // The old code finishes: 0 + 3 + 4.
    assert_eq!(seen.value, Some(FunctionValue::Integer(7)));

    // Unsealing breaks it too.
    let unsealed = compile_under(
        &SEALED_SWAP.replace("define sealed abstract class", "define abstract class"),
        lower::CodegenPolicy::Proved,
    );
    let seen = run_artifacts_across_an_edit(
        &old,
        &unsealed,
        Then::Choose(Choice::UseValue(vec![Value::I64(0)])),
    );
    let mismatch = broken_assumption(&seen).expect("an assumption mismatch");
    assert_eq!(mismatch.now, None);
    assert!(
        mismatch
            .to_string()
            .ends_with("but the new code leaves <shape> open or removes it")
    );
}

#[test]
fn install_refuses_a_method_that_breaks_an_assumed_method_set() {
    // `area`'s send on a `<circle>` is linked, relying on its methods.
    let old = compile_under(SEALED_SWAP, lower::CodegenPolicy::Proved);
    let new = compile_under(
        &SEALED_SWAP.replace(
            "define function pause",
            "define method area(s :: <shape>) => <integer>\n  0\nend;\ndefine function pause",
        ),
        lower::CodegenPolicy::Proved,
    );
    let seen = run_artifacts_across_an_edit(
        &old,
        &new,
        Then::Choose(Choice::UseValue(vec![Value::I64(0)])),
    );
    let mismatch = broken_assumption(&seen).expect("an assumption mismatch");
    assert!(
        mismatch.to_string().starts_with(
            "running code assumes generic area has exactly methods {area(<circle>), area(<square>)}"
        ),
        "{mismatch}"
    );
}

#[test]
fn an_edit_that_breaks_no_relied_on_assumption_is_judged_by_the_layout_alone() {
    // A body edit keeps the layout and every assumption: it installs,
    // and the retried `side` runs the new code.
    let old = compile_under(SEALED_SWAP, lower::CodegenPolicy::Proved);
    let new = compile_under(
        &SEALED_SWAP.replace("signal(make(<oops>))", "signal(make(<oops>)) + 0"),
        lower::CodegenPolicy::Proved,
    );
    let seen = run_artifacts_across_an_edit(
        &old,
        &new,
        Then::Choose(Choice::UseValue(vec![Value::I64(0)])),
    );
    assert_eq!(seen.refused, None);
    assert_eq!(seen.value, Some(FunctionValue::Integer(7)));

    // Code that relies on no sealing makes adding a subclass a plain
    // layout change, which a live install still refuses, by the layout
    // rule rather than an assumption.
    let old = compile_under(SEALED_SWAP, lower::CodegenPolicy::Off);
    let new = compile_under(
        &SEALED_SWAP.replace(
            "define generic area",
            "define class <triangle> (<shape>)\nend;\ndefine generic area",
        ),
        lower::CodegenPolicy::Off,
    );
    let seen = run_artifacts_across_an_edit(
        &old,
        &new,
        Then::Choose(Choice::UseValue(vec![Value::I64(0)])),
    );
    assert_eq!(
        install_mismatch(&seen),
        Some(&interloko_runtime::code::CodeMismatch::Layout)
    );
}

#[test]
fn install_refuses_code_that_changes_the_runtime_layout() {
    let (broken, _) = hot_swap_artifacts();
    let reshaped = CompilerSession::compile_source(
        "shader.loko",
        &HOT_SWAP.replace(
            "  slot radius :: <double-float>;\n",
            "  slot radius :: <double-float>;\n  slot tint :: <double-float>, init-value: 0.0;\n",
        ),
        RuntimeMode::CompileOnly,
    );
    assert_eq!(reshaped.diagnostics, Vec::new());
    let mut refusals = Vec::new();
    let mut asked = 0;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        refusals.push(condition.refused.cloned());
        if asked == 1 {
            Choice::Install(reshaped.code_unit().expect("tape"))
        } else {
            Choice::UseValue(vec![Value::F64(0.25)])
        }
    });
    let value = call_with_chooser(&broken, &mut chooser).expect("use-value resumes");
    // Both failing pixels resume with 0.25 on the original code.
    assert_eq!(value, FunctionValue::Float(1.0));
    assert_eq!(
        refusals,
        vec![
            None,
            Some(driver::LinkError::Mismatch(
                interloko_runtime::code::CodeMismatch::Layout
            )),
            None,
        ]
    );
}

/// An open generic whose only method returns a `<circle>`, so sem infers
/// `make-shape`'s result as `<circle>` and `main` reads `radius` with no
/// runtime class check. `pause` signals `<oops>`, giving the chooser a
/// suspension in which to install an edit.
const SHAPES: &str = "define class <oops> (<object>)\nend;\n\
         define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
         define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
         define generic make-shape(n :: <integer>);\n\
         define method make-shape(n :: <integer>)\n  make(<circle>, radius: n)\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define function main() => <integer>\n  pause() + make-shape(3).radius\nend;";

#[test]
fn contracts_record_the_kinds_lowering_trusts() {
    use interloko_model::types::{Atom, ClassHierarchy, IntRange, Type};
    use interloko_model::{BuiltinValueClass, ClassId};

    let artifacts =
        CompilerSession::compile_source("shapes.loko", SHAPES, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let sem = &artifacts.sem;
    let code = artifacts.code_unit().expect("tape");
    let circle = code.layout.class_id("<circle>").expect("circle");
    let integer = Type::of(Atom::Integer(IntRange::INTEGER), sem);
    let circles = Type::of(Atom::Cone(circle), sem);

    // The open generic's result is inferred from its one method, and the
    // method promises what its generic does.
    let generic = &sem.generics[0];
    let expected = Contract {
        params: vec![integer.clone().into()],
        results: vec![circles.clone().into()],
        rest: false,
    };
    assert_eq!(sem.contract(generic.definition), Some(expected.clone()));
    assert_eq!(
        sem.contract(sem.methods[0].definition),
        Some(expected.clone())
    );
    let main = sem
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main");
    assert_eq!(
        sem.contract(main.definition),
        Some(Contract {
            params: Vec::new(),
            results: vec![integer.into()],
            rest: false,
        })
    );
    assert_eq!(
        sem.contract(sem.classes[circle.0 as usize].definition),
        None
    );

    // The code unit carries them, and its layout compares them as sem
    // does.
    let make_shape = interloko_runtime::code::Definition::Generic(generic.id);
    assert_eq!(code.contracts.get(&make_shape), Some(&expected));
    for (index, class) in sem.classes.iter().enumerate() {
        let id = ClassId(u32::try_from(index).expect("class id"));
        assert_eq!(
            code.layout.superclass(id),
            sem.superclass(id),
            "{}",
            class.name
        );
        assert_eq!(
            code.layout.is_closed(id),
            sem.is_closed(id),
            "{}",
            class.name
        );
    }
    for (kind, name) in BuiltinValueClass::ALL {
        assert_eq!(
            ClassHierarchy::builtin_class(&code.layout, *kind),
            ClassHierarchy::builtin_class(sem, *kind),
            "{name}"
        );
    }
}

#[test]
fn contracts_record_the_signatures_callers_call_callables_with() {
    use interloko_model::contract::CallableContract;

    // `again` returns itself; `use-it` declares the signature it calls
    // its parameter with.
    let source = "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function again(n :: <integer>)\n  again\nend;\n\
             define function use-it(f :: callable(<integer>) => <circle>) => <integer>\n  f(1).radius\nend;";
    let artifacts =
        CompilerSession::compile_source("callables.loko", source, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let sem = &artifacts.sem;
    let layout = &artifacts.code_unit().expect("tape").layout;
    let function = |name: &str| {
        let function = sem
            .functions
            .iter()
            .find(|function| function.name == name)
            .expect("function");
        sem.contract(function.definition).expect("contract")
    };
    let again = function("again");
    assert_eq!(
        again.results[0].signature,
        Some(CallableContract::Enclosing(0)),
        "a self-returning function refers to its own contract"
    );
    assert_eq!(again.check_replaces(&again, layout), Ok(()));

    let use_it = function("use-it");
    assert_eq!(
        use_it.params[0].display(layout).to_string(),
        "callable(<integer>) => <circle>"
    );
}

/// How [`run_across_an_edit`] answers the signal after the install.
enum Then {
    /// Choose this.
    Choose(Choice),
    /// Retry the suspended frame with this name.
    Retry(&'static str),
}

/// What a run saw across an edit.
#[derive(Debug)]
struct AcrossAnEdit {
    /// Why the install was refused, if it was.
    refused: Option<driver::LinkError>,
    /// Why retrying the chosen frame was refused, if it was.
    retry_refused: Option<interloko_runtime::code::CodeMismatch>,
    /// `main`'s value, or `None` when the run failed.
    value: Option<FunctionValue>,
}

/// Runs `old`'s `main`, installs `new` at the first unhandled signal,
/// answers the second with `then`, and resumes any later one with 0.
fn run_across_an_edit(old: &str, new: &str, then: Then) -> AcrossAnEdit {
    let old = CompilerSession::compile_source("shapes.loko", old, RuntimeMode::CompileOnly);
    let new = CompilerSession::compile_source("shapes.loko", new, RuntimeMode::CompileOnly);
    run_artifacts_across_an_edit(&old, &new, then)
}

/// Compiles `source` under codegen `policy`.
fn compile_under(source: &str, policy: lower::CodegenPolicy) -> SessionArtifacts {
    let mut session = CompilerSession::new();
    session.set_typing_config(typing::TypingConfig::default());
    session.set_codegen_policy(policy);
    let id = session.add_source("shapes.loko", source);
    session
        .compile(id, RuntimeMode::CompileOnly)
        .expect("source was just added")
}

/// As [`run_across_an_edit`], for programs already compiled.
fn run_artifacts_across_an_edit(
    old: &SessionArtifacts,
    new: &SessionArtifacts,
    then: Then,
) -> AcrossAnEdit {
    assert_eq!(old.diagnostics, Vec::new());
    assert_eq!(new.diagnostics, Vec::new());
    let mut asked = 0;
    let mut refused = None;
    let mut retry_refused = None;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        match (asked, &then) {
            (1, _) => Choice::Install(new.code_unit().expect("tape")),
            (2, Then::Choose(choice)) => {
                refused = condition.refused.cloned();
                choice.clone()
            }
            (2, Then::Retry(name)) => {
                refused = condition.refused.cloned();
                let frame = condition
                    .frames
                    .iter()
                    .find(|frame| frame.code.name.as_deref() == Some(*name))
                    .expect("the frame to retry is suspended");
                retry_refused = frame.code.retry_refusal.clone();
                Choice::Retry {
                    frame: frame.frame.activation.clone(),
                }
            }
            _ => Choice::UseValue(vec![Value::I64(0)]),
        }
    });
    let value = call_with_chooser(old, &mut chooser).ok();
    AcrossAnEdit {
        refused,
        retry_refused,
        value,
    }
}

/// The contract mismatch `refused` names, as (definition, position, old
/// type, new type).
fn broken_contract(
    mismatch: Option<&interloko_runtime::code::CodeMismatch>,
) -> (String, ContractPosition, String, String) {
    match mismatch {
        Some(interloko_runtime::code::CodeMismatch::Contract(mismatch)) => {
            let ContractBreak::Value { position, .. } = mismatch.change else {
                panic!("expected a type change, got {mismatch:?}");
            };
            (
                mismatch.name.clone(),
                position,
                mismatch.types.0.clone(),
                mismatch.types.1.clone(),
            )
        }
        other => panic!("expected a contract mismatch, got {other:?}"),
    }
}

fn install_mismatch(seen: &AcrossAnEdit) -> Option<&interloko_runtime::code::CodeMismatch> {
    match &seen.refused {
        Some(driver::LinkError::Mismatch(mismatch)) => Some(mismatch),
        _ => None,
    }
}

#[test]
fn a_late_bound_send_must_not_return_a_class_its_caller_did_not_compile_for() {
    // The edit makes `make-shape` return a <square>. The suspended `main`
    // would read the <square>'s side as a <circle>'s radius, so the
    // install is refused and `main` finishes on the old code.
    let new = SHAPES
        .replace("make(<circle>, radius: n)", "make(<square>, side: 40)")
        .replace("pause() + make-shape(3).radius", "pause()");
    let seen = run_across_an_edit(
        SHAPES,
        &new,
        Then::Choose(Choice::UseValue(vec![Value::I64(0)])),
    );
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "make-shape".into(),
            ContractPosition::Result(0),
            "<circle>".into(),
            "<square>".into()
        )
    );
    assert_eq!(
        seen.refused.expect("refused").to_string(),
        "cannot replace running code: make-shape would return <square> as result 1 \
             where callers expect <circle>"
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

#[test]
fn a_retried_method_must_not_return_a_class_its_caller_did_not_compile_for() {
    // The method pauses; the edit would make it return a <square> to the
    // old `main`. The method's contract is its generic's, so the install
    // is refused, and the retry runs the method's old code again.
    let old = SHAPES
        .replace(
            "  make(<circle>, radius: n)\nend",
            "  let p = pause();\n  make(<circle>, radius: n + p)\nend",
        )
        .replace("pause() + make-shape(3).radius", "make-shape(3).radius");
    let new = old
        .replace(
            "  let p = pause();\n  make(<circle>, radius: n + p)",
            "  make(<square>, side: 40)",
        )
        .replace("make-shape(3).radius", "0");
    let seen = run_across_an_edit(&old, &new, Then::Retry("make-shape#method0"));
    assert_eq!(broken_contract(install_mismatch(&seen)).0, "make-shape");
    assert_eq!(seen.retry_refused, None, "nothing superseded the method");
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

/// Classes, a pausing function and `area` for retry tests.
const RETRY_AREA: &str = "define class <oops> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define class <square> (<shape>)\n  slot side :: <integer>;\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define function area(s :: <circle>) => <integer>\n  pause() + s.radius\nend;\n\
         define function main() => <integer>\n  area(make(<circle>, radius: 3))\nend;";

#[test]
fn a_retry_must_not_pass_arguments_the_new_parameters_do_not_accept() {
    // The edit retypes `area`'s parameter to <square>. Functions are
    // called directly within their unit, so the edit installs, but a
    // retry would pass the frame's <circle> to the new `area`, which
    // would read its radius as a side: the retry is refused.
    let new = RETRY_AREA
        .replace(
            "area(s :: <circle>) => <integer>\n  pause() + s.radius",
            "area(s :: <square>) => <integer>\n  s.side * 10",
        )
        .replace("make(<circle>, radius: 3)", "make(<square>, side: 4)");
    let seen = run_across_an_edit(RETRY_AREA, &new, Then::Retry("area"));
    assert_eq!(seen.refused, None, "the edit installs");
    assert_eq!(
        broken_contract(seen.retry_refused.as_ref()),
        (
            "area".into(),
            ContractPosition::Parameter(0),
            "<circle>".into(),
            "<square>".into()
        )
    );
    assert_eq!(seen.value, None, "the refused retry is an invalid choice");
}

#[test]
fn installed_code_initializes_its_own_constants() {
    // `bump` reads `$box` under the old code, which initializes it and
    // counts once. The retried `bump` is the new code's, which reads
    // a `$box` of its own, initialized afresh: so 10, not 11.
    let old = "define class <box> (<object>)\n  slot n :: <integer>, init-value: 0;\nend;\n\
                   define class <oops> (<error>)\nend;\n\
                   define constant $box = make(<box>);\n\
                   define function bump() => <integer>\n  \
                   $box.n := $box.n + 1;\n  signal(make(<oops>));\n  $box.n\nend;\n\
                   define function main() => <integer>\n  bump()\nend;";
    let new = old.replace(
        "$box.n := $box.n + 1;\n  signal(make(<oops>));\n  $box.n",
        "$box.n := $box.n + 10;\n  $box.n",
    );
    let seen = run_across_an_edit(old, &new, Then::Retry("bump"));
    assert_eq!((seen.refused, seen.retry_refused), (None, None));
    assert_eq!(seen.value, Some(FunctionValue::Integer(10)));
}

#[test]
fn a_retry_may_pass_arguments_to_a_widened_parameter() {
    let new = RETRY_AREA.replace(
        "area(s :: <circle>) => <integer>\n  pause() + s.radius",
        "area(s :: <shape>) => <integer>\n  pause() + 7",
    );
    let seen = run_across_an_edit(RETRY_AREA, &new, Then::Retry("area"));
    assert_eq!((seen.refused, seen.retry_refused), (None, None));
    // The new `area` pauses again and resumes with 0.
    assert_eq!(seen.value, Some(FunctionValue::Integer(7)));
}

#[test]
fn a_retry_must_not_return_a_wider_result_than_the_caller_expects() {
    let old = RETRY_AREA.replace(
        "define function main() => <integer>\n  area(make(<circle>, radius: 3))",
        "define function grow(n :: <integer>) => <circle>\n  \
                 make(<circle>, radius: n + pause())\nend;\n\
                 define function main() => <integer>\n  grow(3).radius",
    );
    let new = old
        .replace(
            "grow(n :: <integer>) => <circle>\n  make(<circle>, radius: n + pause())",
            "grow(n :: <integer>) => <shape>\n  make(<square>, side: 40)",
        )
        .replace("grow(3).radius", "0");
    let seen = run_across_an_edit(&old, &new, Then::Retry("grow"));
    assert_eq!(seen.refused, None);
    assert_eq!(
        broken_contract(seen.retry_refused.as_ref()),
        (
            "grow".into(),
            ContractPosition::Result(0),
            "<circle>".into(),
            "<shape>".into()
        )
    );
    assert_eq!(seen.value, None);
}

#[test]
fn a_retry_accepts_a_body_edit_that_keeps_the_contract() {
    // `main` is edited but keeps `() => <integer>`; its retry runs the
    // new body, which pauses again and resumes with 0.
    let new = RETRY_AREA.replace(
        "area(make(<circle>, radius: 3))",
        "area(make(<circle>, radius: 3)) + 100",
    );
    let seen = run_across_an_edit(RETRY_AREA, &new, Then::Retry("main"));
    assert_eq!((seen.refused, seen.retry_refused), (None, None));
    assert_eq!(seen.value, Some(FunctionValue::Integer(103)));

    // Unchanged code installs, supersedes nothing and is retryable.
    let seen = run_across_an_edit(RETRY_AREA, RETRY_AREA, Then::Retry("area"));
    assert_eq!((seen.refused, seen.retry_refused), (None, None));
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

#[test]
fn a_retry_passes_the_arguments_an_assigned_parameter_was_called_with() {
    // `scale` assigns a parameter before pausing: in a register of its
    // own or, when a closure shares it, in a cell; a method's or a
    // keyword's too. The retry runs the new body on the arguments as
    // passed, so `n` is 4 and `by` 10 again, not 40.
    const PAUSE: &str = "define class <oops> (<object>)\nend;\n\
             define function pause() => <integer>\n  signal(make(<oops>))\nend;\n";
    let shared = "\n  let read = method () => <integer> n end;";
    let cases = [
        (
            "define function scale(n :: <integer>) => <integer>\n  \
                 n := n * 10;\n  pause() + n\nend;"
                .into(),
            "scale",
        ),
        (
            alloc::format!(
                "define function scale(n :: <integer>) => <integer>{shared}\n  \
                     n := n * 10;\n  pause() + n\nend;"
            ),
            "scale",
        ),
        (
            "define generic scale(n :: <integer>) => <integer>;\n\
                 define method scale(n :: <integer>) => <integer>\n  \
                 n := n * 10;\n  pause() + n\nend;"
                .into(),
            "scale#method0",
        ),
        (
            "define function scale(n :: <integer>, #key by :: <integer> = 10) => <integer>\n  \
                 by := by * n;\n  pause() + by\nend;"
                .into(),
            "scale",
        ),
    ];
    for (scale, frame) in cases {
        let old =
            alloc::format!("{PAUSE}{scale}\ndefine function main() => <integer>\n  scale(4)\nend;");
        let new = old.replace("  pause() + ", "  1000 + pause() + ");
        let seen = run_across_an_edit(&old, &new, Then::Retry(frame));
        assert_eq!((seen.refused, seen.retry_refused), (None, None), "{scale}");
        assert_eq!(seen.value, Some(FunctionValue::Integer(1040)), "{scale}");
    }
}

/// `pick` declares a `<shape>` result and `size` a `<shape>` parameter;
/// `main` sends both after pausing.
const PICK: &str = "define class <oops> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define generic pick(n :: <integer>) => <shape>;\n\
         define method pick(n :: <integer>) => <circle>\n  make(<circle>, radius: n)\nend;\n\
         define generic size(s :: <shape>) => <integer>;\n\
         define method size(s :: <circle>) => <integer>\n  s.radius\nend;\n\
         define function main() => <integer>\n  pause() + size(pick(3))\nend;";

/// Resumes the pause with 0.
fn resume() -> Then {
    Then::Choose(Choice::UseValue(vec![Value::I64(0)]))
}

/// `main` pauses, then sends `pick` and casts its result, which typing
/// proves from `pick`'s declared `<circle>` result.
const PICK_CAST: &str = "define class <oops> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define class <square> (<shape>)\n  slot side :: <integer>;\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define generic pick(n :: <integer>) => <circle>;\n\
         define method pick(n :: <integer>) => <circle>\n  make(<circle>, radius: n)\nend;\n\
         define function main() => <integer>\n  \
           let p = pause();\n  let s :: <shape> = pick(3);\n  as(<circle>, s).radius + p\nend;";

/// The cast in `PICK_CAST`'s `main`, and what its code does with it.
fn pick_cast(artifacts: &SessionArtifacts) -> (CheckCodegen, Vec<typing::TypingDependency>) {
    let main = function_definition(artifacts, "main");
    let typed = artifacts.typing.definition(main).expect("main is typed");
    let cast = typed
        .decisions
        .iter()
        .find(|decision| decision.check == typing::TypingCheck::Cast)
        .expect("main casts");
    assert_eq!(cast.verdict, typing::TypingVerdict::Proved);
    (artifacts.check_codegen(cast), typed.dependencies(cast))
}

#[test]
fn proved_code_under_a_live_frame_takes_a_body_edit() {
    let old = compile_under(PICK_CAST, lower::CodegenPolicy::Proved);
    // The suspended `main` trusts `pick`'s contract: it does not check
    // the class of what `pick` returns.
    let (codegen, depends_on) = pick_cast(&old);
    assert_eq!(codegen, CheckCodegen::Elided);
    let pick = old
        .sem
        .generics
        .iter()
        .find(|generic| generic.name == "pick")
        .expect("pick is a generic")
        .definition;
    assert_eq!(depends_on, [typing::TypingDependency::Contract(pick)]);

    // A body edit keeps the contract, so it installs, and the old
    // `main` sends `pick` to the new method.
    let new = compile_under(
        &PICK_CAST.replace("radius: n)", "radius: n * 10)"),
        lower::CodegenPolicy::Proved,
    );
    let seen = run_artifacts_across_an_edit(&old, &new, resume());
    assert_eq!(seen.refused, None);
    assert_eq!(seen.value, Some(FunctionValue::Integer(30)));
}

#[test]
fn proved_code_under_a_live_frame_refuses_a_contract_change() {
    let old = compile_under(PICK_CAST, lower::CodegenPolicy::Proved);
    assert_eq!(pick_cast(&old).0, CheckCodegen::Elided);

    // Were this installed, the old `main` would read a <square>'s side
    // as a radius: its cast is gone. The widened contract is refused,
    // and `main` finishes on the old code.
    let new = compile_under(
        &PICK_CAST
            .replace(
                "define generic pick(n :: <integer>) => <circle>;",
                "define generic pick(n :: <integer>) => <shape>;",
            )
            .replace(
                "pick(n :: <integer>) => <circle>\n  make(<circle>, radius: n)",
                "pick(n :: <integer>) => <shape>\n  make(<square>, side: 40)",
            )
            .replace("as(<circle>, s).radius + p", "p"),
        lower::CodegenPolicy::Proved,
    );
    let seen = run_artifacts_across_an_edit(&old, &new, resume());
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "pick".into(),
            ContractPosition::Result(0),
            "<circle>".into(),
            "<shape>".into()
        )
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

#[test]
fn install_accepts_a_generic_whose_result_narrows() {
    let new = PICK
        .replace(
            "pick(n :: <integer>) => <shape>;",
            "pick(n :: <integer>) => <circle>;",
        )
        .replace("radius: n)", "radius: n * 10)");
    let seen = run_across_an_edit(PICK, &new, resume());
    assert_eq!(seen.refused, None);
    // The old `main` sends `pick` to the new method.
    assert_eq!(seen.value, Some(FunctionValue::Integer(30)));
}

#[test]
fn install_refuses_a_generic_whose_result_widens() {
    let old = PICK.replace(
        "pick(n :: <integer>) => <shape>;",
        "pick(n :: <integer>) => <circle>;",
    );
    let seen = run_across_an_edit(&old, PICK, resume());
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "pick".into(),
            ContractPosition::Result(0),
            "<circle>".into(),
            "<shape>".into()
        )
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

#[test]
fn install_refuses_a_generic_whose_parameter_narrows() {
    let new = PICK
        .replace(
            "size(s :: <shape>) => <integer>;",
            "size(s :: <circle>) => <integer>;",
        )
        .replace("pause() + size(pick(3))", "pause()");
    let seen = run_across_an_edit(PICK, &new, resume());
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "size".into(),
            ContractPosition::Parameter(0),
            "<shape>".into(),
            "<circle>".into()
        )
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

/// `maker` is an open generic whose method returns the function
/// `circle-of`, so sem infers its result as that known callable and
/// `main` applies it trusting `circle-of`'s signature: an `<integer>` in,
/// a `<circle>` out, whose `radius` it reads with no class check.
const MAKER: &str = "define class <oops> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define class <square> (<shape>)\n  slot side :: <integer>;\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define function circle-of(n :: <integer>) => <circle>\n  make(<circle>, radius: n)\nend;\n\
         define function big-circle-of(n :: <integer>) => <circle>\n  make(<circle>, radius: n * 10)\nend;\n\
         define function square-of(n :: <integer>) => <square>\n  make(<square>, side: n * 10)\nend;\n\
         define generic maker(n :: <integer>);\n\
         define method maker(n :: <integer>)\n  circle-of\nend;\n\
         define function main() => <integer>\n  pause() + maker(1)(3).radius\nend;";

#[test]
fn a_late_bound_send_must_not_return_a_callable_whose_result_class_changed() {
    // The edit makes `maker` return `square-of`. The suspended `main`
    // would apply it and read the <square>'s side as a <circle>'s radius.
    let new = MAKER
        .replace("  circle-of\nend", "  square-of\nend")
        .replace("pause() + maker(1)(3).radius", "pause()");
    let seen = run_across_an_edit(MAKER, &new, resume());
    assert_ne!(
        seen.value,
        Some(FunctionValue::Integer(30)),
        "the old frame read the <square>'s side as a <circle>'s radius"
    );
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "maker".into(),
            ContractPosition::Result(0),
            "callable(<integer>) => <circle>".into(),
            "callable(<integer>) => <square>".into()
        )
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

#[test]
fn install_refuses_a_returned_callable_whose_parameter_narrows() {
    // Callers pass the callable `maker` returns an <integer>; the new one
    // would accept only a <circle>.
    let old = MAKER
            .replace(
                "define function main() => <integer>\n  pause() + maker(1)(3).radius",
                "define function radius-of(s :: <shape>) => <integer>\n  3\nend;\n\
                 define function circle-radius(s :: <circle>) => <integer>\n  s.radius\nend;\n\
                 define function main() => <integer>\n  pause() + maker(1)(make(<circle>, radius: 3))",
            )
            .replace("  circle-of\nend", "  radius-of\nend");
    let new = old.replace("  radius-of\nend", "  circle-radius\nend");
    let seen = run_across_an_edit(&old, &new, resume());
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "maker".into(),
            ContractPosition::Result(0),
            "callable(<shape>) => <integer>".into(),
            "callable(<circle>) => <integer>".into()
        )
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
}

#[test]
fn install_accepts_a_returned_callable_with_a_compatible_signature() {
    // Another function with `circle-of`'s signature: the old `main`
    // applies the new one.
    let new = MAKER.replace("  circle-of\nend", "  big-circle-of\nend");
    let seen = run_across_an_edit(MAKER, &new, resume());
    assert_eq!(seen.refused, None);
    assert_eq!(seen.value, Some(FunctionValue::Integer(30)));

    // A callable that accepts more and returns less also stands in.
    let old = MAKER
            .replace(
                "define function main() => <integer>\n  pause() + maker(1)(3).radius",
                "define function circle-radius(s :: <circle>) => <shape>\n  s\nend;\n\
                 define function shape-itself(s :: <shape>) => <circle>\n  make(<circle>, radius: 30)\nend;\n\
                 define function main() => <integer>\n  pause() + 0",
            )
            .replace("  circle-of\nend", "  circle-radius\nend");
    let new = old.replace("  circle-radius\nend", "  shape-itself\nend");
    let seen = run_across_an_edit(&old, &new, resume());
    assert_eq!(seen.refused, None);
}

#[test]
fn install_accepts_a_generic_whose_parameter_widens() {
    let old = PICK
        .replace(
            "pick(n :: <integer>) => <shape>;",
            "pick(n :: <integer>) => <circle>;",
        )
        .replace(
            "size(s :: <shape>) => <integer>;",
            "size(s :: <circle>) => <integer>;",
        );
    let new = old
        .replace(
            "size(s :: <circle>) => <integer>;",
            "size(s :: <shape>) => <integer>;",
        )
        .replace("  s.radius\n", "  s.radius * 10\n");
    let seen = run_across_an_edit(&old, &new, resume());
    assert_eq!(seen.refused, None);
    assert_eq!(seen.value, Some(FunctionValue::Integer(30)));
}

/// `main` pauses, then sends `scale`, whose generic limits its
/// parameter, and calls `digit`, which pauses with a limited parameter.
const SCALE: &str = "define class <oops> (<object>)\nend;\n\
         define function pause() => <integer>\n  signal(make(<oops>))\nend;\n\
         define generic scale(n :: limited(<integer>, min: 0, max: 9)) => <integer>;\n\
         define method scale(n :: <integer>) => <integer>\n  n * 10\nend;\n\
         define function digit(n :: limited(<integer>, min: 0, max: 9)) => <integer>\n  pause() + n\nend;\n\
         define function main() => <integer>\n  pause() + scale(3)\nend;";

#[test]
fn install_accepts_a_generic_whose_limited_parameter_widens() {
    // The old `main` checked 3 against 0..=9; the new methods assume
    // only 0..=99, which holds for every value it passes.
    let new = SCALE
        .replace(
            "min: 0, max: 9)) => <integer>;",
            "min: 0, max: 99)) => <integer>;",
        )
        .replace("  n * 10\n", "  n * 100\n");
    let seen = run_across_an_edit(SCALE, &new, resume());
    assert_eq!(seen.refused, None);
    assert_eq!(seen.value, Some(FunctionValue::Integer(300)));
}

#[test]
fn install_refuses_a_generic_whose_limited_parameter_narrows() {
    // The new methods would assume 0..=2 of values the old `main` only
    // checked against 0..=9.
    let new = SCALE
        .replace(
            "min: 0, max: 9)) => <integer>;",
            "min: 0, max: 2)) => <integer>;",
        )
        .replace("pause() + scale(3)", "pause()");
    let seen = run_across_an_edit(SCALE, &new, resume());
    assert_eq!(
        broken_contract(install_mismatch(&seen)),
        (
            "scale".into(),
            ContractPosition::Parameter(0),
            "limited(<integer>, min: 0, max: 9)".into(),
            "limited(<integer>, min: 0, max: 2)".into()
        )
    );
    assert_eq!(seen.value, Some(FunctionValue::Integer(30)));
}

#[test]
fn a_retry_follows_the_limited_parameter_rule() {
    let old = SCALE.replace("pause() + scale(3)", "digit(3)");
    // Widening keeps every argument the frame was called with.
    let wider = old.replace(
        "digit(n :: limited(<integer>, min: 0, max: 9))",
        "digit(n :: limited(<integer>, min: -9, max: 9))",
    );
    let seen = run_across_an_edit(&old, &wider, Then::Retry("digit"));
    assert_eq!((seen.refused, seen.retry_refused), (None, None));
    assert_eq!(seen.value, Some(FunctionValue::Integer(3)));
    // Narrowing would hand the new body a 3 it assumes is at most 2.
    let narrower = old
        .replace(
            "digit(n :: limited(<integer>, min: 0, max: 9))",
            "digit(n :: limited(<integer>, min: 0, max: 2))",
        )
        .replace("digit(3)", "digit(2)");
    let seen = run_across_an_edit(&old, &narrower, Then::Retry("digit"));
    assert_eq!(seen.refused, None, "the edit installs");
    assert_eq!(
        broken_contract(seen.retry_refused.as_ref()),
        (
            "digit".into(),
            ContractPosition::Parameter(0),
            "limited(<integer>, min: 0, max: 9)".into(),
            "limited(<integer>, min: 0, max: 2)".into()
        )
    );
    assert_eq!(seen.value, None, "the refused retry is an invalid choice");
}

#[test]
fn a_hot_swapped_run_records_and_replays_across_units() {
    let (broken, fixed) = hot_swap_artifacts();
    let mut chooser = HotSwap {
        fixed: &fixed,
        asked: 0,
        superseded: Vec::new(),
    };
    let outcome = broken
        .call_function_with(
            "main",
            &[],
            Some(ExecutionTraceDetail::Boundaries),
            CallServices {
                host_functions: None,
                chooser: Some(&mut chooser),
            },
        )
        .expect("retry recovers");
    assert_eq!(outcome.value, FunctionValue::Float(0.5));
    let trace = outcome.trace.expect("trace was requested");
    let recording = trace.recording();
    assert_eq!(recording.status(), Ok(()));
    assert_eq!(recording.units().len(), 2, "the edit was installed mid-run");
    assert!(
        recording
            .units()
            .nth(1)
            .is_some_and(|unit| unit.installed.is_some())
    );
    match recording.replay() {
        Ok(execution_tape::recording::ReplayOutcome::Returned(_)) => {}
        other => panic!("replay should reproduce the hot-swapped run, got {other:?}"),
    }
}

const SEND_CACHE: &str = "define class <too-heavy> (<object>)\nend;\n\
         define class <shape> (<object>)\n  slot size :: <integer>, init-value: 1;\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 1;\nend;\n\
         define generic weight(s :: <shape>) => <integer>;\n\
         define method weight(s :: <shape>) => <integer>\n  1\nend;\n\
         define method weight(s :: <circle>) => <integer>\n  10\nend;\n\
         define function check(w :: <integer>) => <integer>\n  if (w > 50) signal(make(<too-heavy>)) else w end\nend;\n\
         define function main() => <integer>\n  let c = make(<circle>);\n  weight(c) + weight(c) + check(100) + weight(c)\nend;";

#[test]
fn sends_select_methods_in_the_runtime_and_installs_clear_the_cache() {
    // Without typing facts every send asks the runtime.
    let off = lower::CodegenPolicy::Off;
    let original = compile_under(SEND_CACHE, off);
    let heavier = compile_under(
        &SEND_CACHE.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        off,
    );
    assert_eq!(original.diagnostics, Vec::new());
    assert_eq!(heavier.diagnostics, Vec::new());

    // `weight` dispatches on an object, so the runtime calls the method
    // itself instead of the dispatcher.
    let plan = original.tape.as_ref().unwrap().code.dispatch[0]
        .as_ref()
        .expect("weight is selected in the runtime");
    assert!(plan.cases.iter().all(|case| case.direct));
    assert!(
        original
            .dump_stage(DumpStage::Lowered)
            .contains("guarded-send g0 ")
    );

    // The first two sends select and cache `weight(<circle>)`. The signal
    // installs a heavier circle and resumes with 0; the last send, with
    // the same argument classes, must reach the new method: 10 + 10 + 0
    // + 20. A cached choice from before the install would give 30.
    let mut asked = 0;
    let mut caches = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        assert!(condition.refused.is_none());
        caches.push(condition.runtime.send_cache());
        match asked {
            1 => Choice::Install(heavier.code_unit().expect("tape")),
            _ => Choice::UseValue(vec![Value::I64(0)]),
        }
    });
    let value = call_with_chooser(&original, &mut chooser).expect("use-value resumes");
    assert_eq!(value, FunctionValue::Integer(40));
    assert_eq!(asked, 2);
    // The sends to `weight` share one guard: the first missed it and
    // asked the host, which cached the choice, and the second hit it.
    // The install emptied the host's cache and moved it to the new unit.
    let cache = |unit, entries| {
        Some(interloko_runtime::SendCacheReport {
            newest: execution_tape::value::UnitId(unit),
            entries,
            inline: true,
            sends: 1,
            hits: 0,
        })
    };
    assert_eq!(caches, [cache(0, 1), cache(1, 0)]);
}

#[test]
fn a_cached_send_after_an_install_selects_the_new_method() {
    // Two sends before the install and two after it: the second of each
    // pair is a cache hit, and the one after the install answers with
    // the new unit's method: 10 + 10 + 0 + 20 + 20.
    let source = SEND_CACHE.replace(
        "check(100) + weight(c)",
        "check(100) + weight(c) + weight(c)",
    );
    let off = lower::CodegenPolicy::Off;
    let original = compile_under(&source, off);
    let heavier = compile_under(
        &source.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        off,
    );
    let tape = original.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut asked = 0;
    let outcome = driver::run(
        &mut vm,
        &tape.code,
        tape.main.expect("main"),
        &[],
        TurnOptions::default(),
        &mut Scripted(|_: &UnhandledCondition<'_>| {
            asked += 1;
            match asked {
                1 => Choice::Install(heavier.code_unit().expect("tape")),
                _ => Choice::UseValue(vec![Value::I64(0)]),
            }
        }),
    )
    .expect("use-value resumes");
    assert_eq!(outcome.outputs, vec![Value::I64(10 + 10 + 20 + 20)]);
    // The first send fills `weight`'s guard and the second hits it. The
    // install empties it, and the original unit's sends after it never
    // cache the new unit's method, so each asks the host, whose own cache
    // answers the second.
    assert_eq!((outcome.stats.sends, outcome.stats.send_cache_hits), (3, 1));
    assert_eq!(vm.host().send_cache(), None, "a run's sends end with it");
}

/// [`SEND_CACHE`] without the signal: `main` weighs a <circle> twice.
const WEIGH_TWICE: &str = "define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\nend;\n\
         define generic weight(s :: <shape>) => <integer>;\n\
         define method weight(s :: <shape>) => <integer>\n  1\nend;\n\
         define method weight(s :: <circle>) => <integer>\n  10\nend;\n\
         define function main() => <integer>\n  let c = make(<circle>);\n  weight(c) + weight(c)\nend;";

#[test]
fn a_runtime_image_sends_to_the_code_each_call_runs() {
    // One image runs a program, an edit of a method's body that keeps
    // the layout, and the program again. Each call runs in a VM of its
    // own whose unit has the same id, and its sends select from the code
    // it runs, never from another call's choices.
    let off = lower::CodegenPolicy::Off;
    let original = compile_under(WEIGH_TWICE, off);
    let heavier = compile_under(
        &WEIGH_TWICE.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        off,
    );
    let mut image = original.runtime().expect("runnable");
    let mut call = |artifacts: &SessionArtifacts| {
        image
            .call_function(artifacts, "main", &[], None)
            .expect("main runs")
            .value
    };
    assert_eq!(call(&original), FunctionValue::Integer(20));
    assert_eq!(call(&heavier), FunctionValue::Integer(40));
    assert_eq!(call(&original), FunctionValue::Integer(20));
}

#[test]
fn sends_after_add_method_or_rewind_select_from_the_new_code() {
    // Only `weight(<shape>)` applies to a <circle> at first. Adding
    // `weight(<circle>)` changes the layout, so an image made before
    // refuses the new code rather than running it, and a new image sends
    // to the new method. Rewinding the mutation restores the layout,
    // and the old image's sends find `weight(<shape>)` again.
    let source = WEIGH_TWICE.replace(
        "define method weight(s :: <circle>) => <integer>\n  10\nend;\n",
        "",
    );
    let mut artifacts = compile_under(&source, lower::CodegenPolicy::Off);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut image = artifacts.runtime().expect("runnable");
    let main = |image: &mut SessionRuntime, artifacts: &SessionArtifacts| {
        image
            .call_function(artifacts, "main", &[], None)
            .map(|outcome| outcome.value)
    };
    assert_eq!(
        main(&mut image, &artifacts).ok(),
        Some(FunctionValue::Integer(2))
    );

    artifacts
        .apply_mutation(SessionMutation::AddMethod {
            generic: generic_id(&artifacts, "weight"),
            method_source: "define method weight(c :: <circle>) => <integer>\n  10\nend;".into(),
        })
        .expect("adds the method");
    assert!(
        artifacts
            .dump_stage(DumpStage::Lowered)
            .contains("guarded-send g0 "),
        "the sends stay dynamic"
    );
    assert!(matches!(
        main(&mut image, &artifacts),
        Err(FunctionCallError::RuntimeLayoutChanged)
    ));
    let mut fresh = artifacts.runtime().expect("runnable");
    assert_eq!(
        main(&mut fresh, &artifacts).ok(),
        Some(FunctionValue::Integer(20))
    );

    artifacts.rewind_to(None).expect("rewinds");
    assert_eq!(
        main(&mut image, &artifacts).ok(),
        Some(FunctionValue::Integer(2))
    );
}

#[test]
fn an_inline_send_that_finds_no_method_signals_and_takes_a_value() {
    // Without typing facts `measure` sends `pick` and `area` dynamically,
    // and the host answers both inline. Neither has a method for a
    // <square>, so each answer is the generic's dispatcher, which
    // signals `<no-applicable-method>`; use-value resumes each send.
    let artifacts = compile_under(NO_METHOD, lower::CodegenPolicy::Off);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut seen = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        let report = condition.no_applicable_method();
        let generic = report.map(|report| report.generic);
        seen.push((
            generic.clone(),
            condition.runtime.send_cache().map(|cache| cache.inline),
        ));
        if generic.as_deref() == Some("pick") {
            Choice::UseValue(vec![register_of_class(condition, "<circle>")])
        } else {
            Choice::UseValue(vec![Value::I64(4)])
        }
    });
    let value = call_with_chooser(&artifacts, &mut chooser).expect("use-value resumes");
    // pick's value is the spare <circle> of radius 5: 5 + 4 + 5.
    assert_eq!(value, FunctionValue::Integer(14));
    assert_eq!(
        seen,
        [
            (Some(String::from("pick")), Some(true)),
            (Some(String::from("area")), Some(true)),
        ]
    );
}

#[test]
fn a_run_a_chooser_panics_out_of_closes_its_sends() {
    // `main` sends, then signals; the chooser panics while every frame
    // is live. Unwinding out of the driver still closes the run's
    // sends, so a later turn the driver does not run has its send
    // refused instead of answered from the abandoned run's units.
    let artifacts = compile_under(SEND_CACHE, lower::CodegenPolicy::Off);
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let main = tape_function(&artifacts, "main");
    let mut opened = None;
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        driver::run_installed(
            &mut vm,
            &mut installed,
            main,
            &[],
            TurnOptions::default(),
            &mut Scripted(|condition: &UnhandledCondition<'_>| -> Choice {
                opened = condition.runtime.send_cache();
                panic!("the chooser fails")
            }),
        )
    }));
    assert!(panicked.is_err(), "the panic leaves the run");
    // Both sends to `weight` share a guard, so only the first asked.
    assert!(opened.is_some_and(|cache| cache.inline && cache.sends == 1));
    assert_eq!(vm.host().send_cache(), None);
    assert!(!vm.host().is_synchronous(
        interloko_runtime::code::CODE_DISPATCH,
        execution_tape::host::SigHash(0)
    ));
    let trap = vm
        .run(
            execution_tape::value::FuncRef::new(installed.unit(), main),
            &[],
            execution_tape::trace::TraceMask::NONE,
            None,
        )
        .expect_err("nothing answers the send");
    // The panic left the guards the run filled: its sends call what the
    // run selected, and the signal after them finds no driver.
    assert!(
        matches!(
            &trap.trap,
            execution_tape::vm::Trap::HostCallFailed {
                symbol,
                error: HostError::UnknownSymbol,
                ..
            } if &**symbol == interloko_runtime::control::CONDITION_SIGNAL
        ),
        "{trap:?}"
    );
}

#[test]
fn sends_outside_a_driver_run_are_answered_only_by_their_guards() {
    // The host answers sends for an open run only. After the run, a
    // turn the driver does not run still sends through the guards the
    // run filled, which name the methods it selected, and a send that
    // misses fails as an unknown import instead of selecting from the
    // finished run's units. The next driver run starts the guards over.
    let artifacts = compile_under(WEIGH_TWICE, lower::CodegenPolicy::Off);
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let main = tape_function(&artifacts, "main");
    let outputs = run_driver(&mut vm, &mut installed, main, &[], |_| Choice::Abort);
    assert_eq!(outputs, vec![Value::I64(20)]);
    let entry = execution_tape::value::FuncRef::new(installed.unit(), main);
    let run = |vm: &mut Vm<InterlokoHost>| {
        vm.run(entry, &[], execution_tape::trace::TraceMask::NONE, None)
    };
    assert_eq!(run(&mut vm).expect("the guards answer"), [Value::I64(20)]);
    assert_eq!(vm.host().send_cache(), None);
    for site in &tape.code.sites {
        vm.relink_guarded(
            installed.unit(),
            site.link,
            execution_tape::vm::LinkGuard::Unfilled,
            execution_tape::value::FuncRef::new(
                installed.unit(),
                tape.code.generics[site.generic.0 as usize],
            ),
        )
        .expect("empties the guard");
    }
    let trap = run(&mut vm).expect_err("nothing answers the send");
    assert!(
        matches!(
            &trap.trap,
            execution_tape::vm::Trap::HostCallFailed {
                symbol,
                error: HostError::UnknownSymbol,
                ..
            } if &**symbol == interloko_runtime::code::CODE_FILL
        ),
        "{trap:?}"
    );
    let outputs = run_driver(&mut vm, &mut installed, main, &[], |_| Choice::Abort);
    assert_eq!(outputs, vec![Value::I64(20)]);
}

#[test]
fn a_linked_send_reaches_a_method_installed_while_its_frame_waits() {
    // Typing proves `c` is a <circle>, so every `weight(c)` calls the
    // method through one link. The install must repoint it for the send
    // `main` makes after resuming: 10 + 10 + 0 + 20, not 30.
    let proved = lower::CodegenPolicy::Proved;
    let original = compile_under(SEND_CACHE, proved);
    let heavier = compile_under(
        &SEND_CACHE.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        proved,
    );
    assert_eq!(original.diagnostics, Vec::new());
    let lowered = original.dump_stage(DumpStage::Lowered);
    assert!(lowered.contains("linked-send m1"), "{lowered}");
    assert!(!lowered.contains("select-method g0("), "{lowered}");
    let code = original.code_unit().expect("tape");
    let program = code.program.program();
    assert_eq!(
        program.links.len(),
        code.layout.methods.len() + code.layout.generics.len(),
        "a link per method, then one per generic"
    );
    assert_eq!(
        program.link_name(execution_tape::program::LinkId(1)),
        Some("weight(<circle>)")
    );
    assert_eq!(
        lowered.matches("linked-send m1").count(),
        3,
        "every send of weight(c) calls the <circle> method's link"
    );

    let mut asked = 0;
    let mut after = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        assert!(condition.refused.is_none());
        match asked {
            1 => {
                let [link] = condition.links else {
                    panic!("one link, got {:?}", condition.links);
                };
                assert_eq!(
                    (link.name.as_str(), link.target.unit.0),
                    ("weight(<circle>)", 0)
                );
                Choice::Install(heavier.code_unit().expect("tape"))
            }
            _ => {
                after = condition.links.to_vec();
                Choice::UseValue(vec![Value::I64(0)])
            }
        }
    });
    let value = call_with_chooser(&original, &mut chooser).expect("use-value resumes");
    assert_eq!(value, FunctionValue::Integer(40));
    // Both units' links now name the new unit's method.
    assert_eq!(after.len(), 2);
    for link in &after {
        assert_eq!(link.target.unit.0, 1, "{link:?}");
        assert!(matches!(
            link.definition,
            Some(interloko_runtime::code::Definition::Method(_))
        ));
    }
}

/// The tape function of source function `name` in `artifacts`.
fn tape_function(artifacts: &SessionArtifacts, name: &str) -> execution_tape::value::FuncId {
    artifacts
        .code_unit()
        .expect("tape")
        .functions
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, func)| *func)
        .unwrap_or_else(|| panic!("no function {name}"))
}

/// Runs `entry` of `installed` in `vm` with `args`, answering conditions
/// with `choose`, and returns its outputs.
fn run_driver(
    vm: &mut Vm<InterlokoHost>,
    installed: &mut Installed,
    entry: execution_tape::value::FuncId,
    args: &[Value],
    choose: impl FnMut(&UnhandledCondition<'_>) -> Choice,
) -> Vec<Value> {
    driver::run_installed(
        vm,
        installed,
        entry,
        args,
        TurnOptions::default(),
        &mut Scripted(choose),
    )
    .expect("the run completes")
    .outputs
}

/// Six classes under `<shape>`; `weigh` sends `weight` to whichever it
/// is given, so its one send site sees every class.
const SIX_SHAPES: &str = "define class <shape> (<object>)\nend;\n\
         define class <a> (<shape>)\nend;\ndefine class <b> (<shape>)\nend;\n\
         define class <c> (<shape>)\nend;\ndefine class <d> (<shape>)\nend;\n\
         define class <e> (<shape>)\nend;\ndefine class <f> (<shape>)\nend;\n\
         define class <aa> (<a>)\nend;\n\
         define generic weight(s :: <shape>) => <integer>;\n\
         define method weight(s :: <shape>) => <integer>\n  1\nend;\n\
         define method weight(s :: <a>) => <integer>\n  10\nend;\n\
         define method weight(s :: <aa>) => <integer>\n  100\nend;\n\
         define function weigh(s :: <shape>) => <integer>\n  weight(s)\nend;\n\
         define function heavy(a :: <a>) => <integer>\n  weight(a)\nend;\n\
         define function weigh-heavy() => <integer>\n  heavy(make(<a>))\nend;\n\
         define function main() => <integer>\n  \
           weigh(make(<a>)) + weigh(make(<a>)) + weigh(make(<b>)) + weigh(make(<c>)) \
           + weigh(make(<d>)) + weigh(make(<e>)) + weigh(make(<f>)) + weigh(make(<f>))\nend;";

/// The guarded link `artifacts`' sends to `weight` share.
fn weight_link(artifacts: &SessionArtifacts) -> execution_tape::program::LinkId {
    let generic = generic_id(artifacts, "weight");
    let code = &artifacts.tape.as_ref().expect("tape").code;
    let link = code.send_link(interloko_model::GenericFunctionId(generic.0));
    assert!(
        code.sites.iter().any(|site| site.link == link),
        "weight is sent to"
    );
    link
}

/// Asserts that every filled guard of every unit in `vm` names code of
/// its own unit.
fn assert_guards_stay_in_their_units(vm: &Vm<InterlokoHost>) {
    let units = vm.units();
    for unit in 0..units.len() {
        let unit = execution_tape::value::UnitId(u32::try_from(unit).expect("few units"));
        for site in units.guarded_links(unit) {
            if site.guard != execution_tape::vm::LinkGuard::Unfilled {
                assert_eq!(site.target.unit, unit, "{site:?}");
            }
        }
    }
}

/// Runs `main` of [`SEND_CACHE`] outside the driver, where nothing
/// answers a send that misses its guard.
fn assert_sends_outside_the_driver_miss(
    vm: &mut Vm<InterlokoHost>,
    installed: &Installed,
    main: execution_tape::value::FuncId,
) {
    let trap = vm
        .run(
            execution_tape::value::FuncRef::new(installed.unit(), main),
            &[],
            execution_tape::trace::TraceMask::NONE,
            None,
        )
        .expect_err("nothing answers the send");
    assert!(
        matches!(
            &trap.trap,
            execution_tape::vm::Trap::HostCallFailed {
                symbol,
                error: HostError::UnknownSymbol,
                ..
            } if &**symbol == interloko_runtime::code::CODE_FILL
        ),
        "{trap:?}"
    );
}

#[test]
fn a_turn_after_an_install_reaches_no_other_units_code_through_a_guard() {
    // The run installs a heavier circle while `check` waits. Its sends
    // then reach the new method, but the original unit's guards were
    // emptied by the install and never cache another unit's code, so a
    // turn the driver does not run still misses instead of calling it.
    let off = lower::CodegenPolicy::Off;
    let original = compile_under(SEND_CACHE, off);
    let heavier = compile_under(
        &SEND_CACHE.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        off,
    );
    let tape = original.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let main = tape_function(&original, "main");
    let mut asked = 0;
    let outputs = run_driver(&mut vm, &mut installed, main, &[], |_| {
        asked += 1;
        match asked {
            1 => Choice::Install(heavier.code_unit().expect("tape")),
            _ => Choice::UseValue(vec![Value::I64(0)]),
        }
    });
    assert_eq!(outputs, vec![Value::I64(10 + 10 + 20)]);
    assert_guards_stay_in_their_units(&vm);
    let link = weight_link(&original);
    assert_eq!(
        vm.units()
            .guarded_link(installed.unit(), link)
            .expect("guarded")
            .guard,
        execution_tape::vm::LinkGuard::Unfilled
    );
    assert_sends_outside_the_driver_miss(&mut vm, &installed, main);
}

#[test]
fn a_chooser_that_panics_after_an_install_leaves_no_guard_reaching_it() {
    // As above, but the chooser panics after its install, so the run
    // never finishes: the install itself emptied the original unit's
    // guards, so nothing depends on the run ending.
    let off = lower::CodegenPolicy::Off;
    let original = compile_under(SEND_CACHE, off);
    let heavier = compile_under(
        &SEND_CACHE.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        off,
    );
    let tape = original.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let main = tape_function(&original, "main");
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut asked = 0;
        driver::run_installed(
            &mut vm,
            &mut installed,
            main,
            &[],
            TurnOptions::default(),
            &mut Scripted(|_: &UnhandledCondition<'_>| -> Choice {
                asked += 1;
                match asked {
                    1 => Choice::Install(heavier.code_unit().expect("tape")),
                    _ => panic!("the chooser fails"),
                }
            }),
        )
    }));
    assert!(panicked.is_err(), "the panic leaves the run");
    assert_eq!(vm.units().len(), 2, "the install happened");
    assert_guards_stay_in_their_units(&vm);
    assert_sends_outside_the_driver_miss(&mut vm, &installed, main);
}

#[test]
fn another_installs_closure_sends_through_no_guard_its_runs_filled() {
    // A closure the first install made sends `weight`. Run by the first
    // install, it fills that unit's guard; run in a run of a second
    // install, it is foreign code, and its send must reach the driver,
    // which refuses it, instead of the method the guard cached.
    let source = "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define generic weight(s :: <shape>) => <integer>;\n\
             define method weight(s :: <shape>) => <integer>\n  1\nend;\n\
             define method weight(s :: <circle>) => <integer>\n  10\nend;\n\
             define function maker() => <function>\n  \
               method (s :: <shape>) => <integer> weight(s) end\nend;\n\
             define function use(f :: <function>) => <integer>\n  \
               let r :: <integer> = f(make(<circle>));\n  r\nend;\n";
    let off = lower::CodegenPolicy::Off;
    let first = compile_under(source, off);
    let second = compile_under(
        &source.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
        off,
    );
    let tape = first.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut first_installed = driver::install(&mut vm, &tape.code).expect("installs");
    let made = run_driver(
        &mut vm,
        &mut first_installed,
        tape_function(&first, "maker"),
        &[],
        |_| Choice::Abort,
    );
    let use_first = tape_function(&first, "use");
    let used = run_driver(&mut vm, &mut first_installed, use_first, &made, |_| {
        Choice::Abort
    });
    assert_eq!(used, vec![Value::I64(10)], "the guard is warm");
    let mut second_installed =
        driver::install(&mut vm, &second.tape.as_ref().expect("tape").code).expect("installs");
    let refused = driver::run_installed(
        &mut vm,
        &mut second_installed,
        tape_function(&second, "use"),
        &made,
        TurnOptions::default(),
        &mut Scripted(|_: &UnhandledCondition<'_>| Choice::Abort),
    );
    assert!(
        matches!(
            refused,
            Err(RunFailure::Control {
                fault: ControlFault::ForeignCode { unit },
                ..
            }) if unit == first_installed.unit()
        ),
        "{refused:?}"
    );
    assert_guards_stay_in_their_units(&vm);
}

#[test]
fn editing_one_function_leaves_another_functions_tape_unchanged() {
    // Sends share one link per generic, numbered by the layout, and
    // what they need is declared after every body, so a send added to
    // `g` renumbers nothing `f` uses, its lazily declared host calls
    // included.
    let source = "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define generic weight(s :: <shape>) => <integer>;\n\
             define method weight(s :: <shape>) => <integer>\n  1\nend;\n\
             define method weight(s :: <circle>) => <integer>\n  10\nend;\n\
             define generic pair(s :: <shape>, t :: <shape>) => <double-float>;\n\
             define method pair(s :: <shape>, t :: <shape>) => <double-float>\n  1.0\nend;\n\
             define method pair(s :: <circle>, t :: <shape>) => <double-float>\n  2.0\nend;\n\
             define function f(s :: <shape>, x :: <object>) => <integer>\n  \
               let k = as(<function>, x);\n  let r :: <integer> = (k)(1);\n  \
               weight(s) + r\nend;\n\
             define function g(s :: <shape>) => <integer>\n  1\nend;";
    let edited = source.replace(
        "define function g(s :: <shape>) => <integer>\n  1\nend;",
        "define function g(s :: <shape>) => <integer>\n  \
               if (pair(s, s) > 1.0) 2 else 1 end\nend;",
    );
    let bytes = |source: &str| {
        let artifacts = compile_under(source, lower::CodegenPolicy::Proved);
        assert_eq!(artifacts.diagnostics, Vec::new());
        let tape = artifacts.tape.as_ref().expect("tape");
        let f = tape_function(&artifacts, "f");
        let g = tape_function(&artifacts, "g");
        let program = &tape.code.program;
        let body = |func| {
            program
                .function(func)
                .expect("function")
                .bytecode()
                .to_vec()
        };
        (body(f), body(g))
    };
    let (f_before, g_before) = bytes(source);
    let (f_after, g_after) = bytes(&edited);
    assert_ne!(g_before, g_after, "g changed");
    assert_eq!(
        f_before, f_after,
        "f's bytecode does not depend on g's sends"
    );
}

#[test]
fn a_guarded_send_caches_what_it_sees_until_it_sees_too_much() {
    let artifacts = compile_under(SIX_SHAPES, lower::CodegenPolicy::Off);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let main = tape_function(&artifacts, "main");
    // 10 + 10 + 1 * 6.
    let outputs = run_driver(&mut vm, &mut installed, main, &[], |_| Choice::Abort);
    assert_eq!(outputs, vec![Value::I64(26)]);
    let site = vm
        .units()
        .guarded_link(installed.unit(), weight_link(&artifacts))
        .expect("weigh's send is guarded");
    // <a> filled the empty guard and hit it once; <b> through <e> each
    // missed and refilled it, and the fifth fill gave up on keys.
    assert_eq!(site.misses, 5);
    assert_eq!(site.guard, execution_tape::vm::LinkGuard::Megamorphic);
    let dispatcher = tape.code.generics[0];
    assert_eq!(
        site.target,
        execution_tape::value::FuncRef::new(installed.unit(), dispatcher)
    );
    // The next run of the same code keeps what the guard holds, so the
    // site does not miss again.
    let outputs = run_driver(&mut vm, &mut installed, main, &[], |_| Choice::Abort);
    assert_eq!(outputs, vec![Value::I64(26)]);
    let site = vm
        .units()
        .guarded_link(installed.unit(), weight_link(&artifacts))
        .expect("weigh's send is guarded");
    assert_eq!(site.misses, 5);
}

#[test]
fn a_guarded_send_starts_with_the_class_its_declared_type_names() {
    // `heavy`'s `<a>` may be an `<aa>`, whose method differs, so typing
    // cannot prove `weight(a)`'s method; the guard starts with `<a>` and
    // the method it selects, so the send never misses. `heavy` is the
    // program's only send to `weight`.
    let source = SIX_SHAPES
        .split_once("define function weigh(")
        .map(|(head, _)| head)
        .expect("weigh follows the methods")
        .to_string()
        + "define function heavy(a :: <a>) => <integer>\n  weight(a)\nend;\n\
               define function weigh-heavy() => <integer>\n  heavy(make(<a>))\nend;";
    let artifacts = compile_under(&source, lower::CodegenPolicy::Proved);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let entry = tape_function(&artifacts, "weigh-heavy");
    let outputs = run_driver(&mut vm, &mut installed, entry, &[], |_| Choice::Abort);
    assert_eq!(outputs, vec![Value::I64(10)]);
    let link = weight_link(&artifacts);
    let site = vm
        .units()
        .guarded_link(installed.unit(), link)
        .expect("heavy's send is guarded");
    assert_eq!(site.misses, 0);
    let class_a = tape.runtime().class_id("<a>").expect("<a>");
    assert_eq!(
        site.guard,
        execution_tape::vm::LinkGuard::Keys(
            execution_tape::vm::GuardKeys::new(&[u64::from(class_a.0)]).expect("one key")
        )
    );
    // The guard is an observation: the unit assumes nothing about it.
    assert!(
        tape.code.assumptions.is_empty(),
        "{:?}",
        tape.code.assumptions
    );
    let index = artifacts
        .sem
        .functions
        .iter()
        .position(|function| function.name == "heavy")
        .expect("heavy");
    let claims = artifacts
        .explain_claims(
            &format!("function:f{index}"),
            crate::claims::ClaimDetail::Full,
        )
        .expect("claims for heavy");
    assert!(claims.contains("(guarded-observed=1)"), "{claims}");
    assert!(claims.contains("guarded-observed"), "{claims}");
}

#[test]
fn a_rerun_sends_to_its_own_methods_after_a_run_installed_newer_ones() {
    // The first run installs a heavier circle while `check` waits, so
    // its last send weighs 20. A second run of the same unit in the same
    // VM starts from that unit's own methods again, as its dynamic sends
    // do: 10 + 0 + 10.
    let outcomes = [lower::CodegenPolicy::Off, lower::CodegenPolicy::Proved].map(|policy| {
        let original = compile_under(SEND_CACHE, policy);
        let heavier = compile_under(
            &SEND_CACHE.replace("<integer>\n  10\nend;", "<integer>\n  20\nend;"),
            policy,
        );
        let tape = original.tape.as_ref().expect("tape");
        let mut vm = Vm::new(
            InterlokoHost::new(tape.runtime().clone()),
            Limits::default(),
        );
        let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
        let main = tape_function(&original, "main");
        let mut asked = 0;
        let first = run_driver(&mut vm, &mut installed, main, &[], |_| {
            asked += 1;
            match asked {
                1 => Choice::Install(heavier.code_unit().expect("tape")),
                _ => Choice::UseValue(vec![Value::I64(0)]),
            }
        });
        let second = run_driver(&mut vm, &mut installed, main, &[], |_| {
            Choice::UseValue(vec![Value::I64(0)])
        });
        (first, second)
    });
    assert_eq!(
        outcomes[0], outcomes[1],
        "linked sends follow dynamic dispatch"
    );
    assert_eq!(
        outcomes[1],
        (
            vec![Value::I64(10 + 10 + 20)],
            vec![Value::I64(10 + 10 + 10)]
        )
    );
}

/// `main` stops, and once a chooser has installed newer code and
/// retried it, returns `probe`; `use` stops before applying a callable.
const PROBE: &str = "define class <stop> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\nend;\n\
         define generic weight(s :: <shape>) => <integer>;\n\
         define method weight(s :: <circle>) => <integer>\n  10\nend;\n\
         define function stop() => <integer>\n  signal(make(<stop>))\nend;\n\
         define function probe() => <integer>\n  let c = make(<circle>);\n  weight(c)\nend;\n\
         define function main() => <callable>\n  let x = stop();\n  probe\nend;\n\
         define function apply-it(f :: <callable>) => <integer>\n  f()\nend;\n\
         define function use(f :: <callable>) => <integer>\n  let x = stop();\n  f()\nend;";

#[test]
fn linked_sends_of_code_from_earlier_runs_follow_each_run() {
    // Run 1 installs B (weight 20) and retries `main`, which returns B's
    // `probe`. Run 2 applies it from A: its dynamic send selects from A,
    // so 10. Run 3 installs C (weight 30) before applying it: 30. Linked
    // sends must agree in every unit, B's included.
    let weighs = |weight: i64, stops: bool| {
        let source = PROBE.replace(
            "<integer>\n  10\nend;",
            &format!("<integer>\n  {weight}\nend;"),
        );
        if stops {
            source
        } else {
            source.replace("let x = stop();\n  probe", "let x = 0;\n  probe")
        }
    };
    let outcomes = [lower::CodegenPolicy::Off, lower::CodegenPolicy::Proved].map(|policy| {
        let a = compile_under(&weighs(10, true), policy);
        let b = compile_under(&weighs(20, false), policy);
        let c = compile_under(&weighs(30, false), policy);
        assert_eq!(a.diagnostics, Vec::new());
        let tape = a.tape.as_ref().expect("tape");
        let mut vm = Vm::new(
            InterlokoHost::new(tape.runtime().clone()),
            Limits::default(),
        );
        let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
        let mut asked = 0;
        let probe = run_driver(
            &mut vm,
            &mut installed,
            tape_function(&a, "main"),
            &[],
            |condition| {
                asked += 1;
                match asked {
                    1 => Choice::Install(b.code_unit().expect("tape")),
                    _ => {
                        let main = condition
                            .frames
                            .iter()
                            .find(|frame| frame.code.name.as_deref() == Some("main"))
                            .expect("main waits");
                        Choice::Retry {
                            frame: main.frame.activation.clone(),
                        }
                    }
                }
            },
        );
        let applied = run_driver(
            &mut vm,
            &mut installed,
            tape_function(&a, "apply-it"),
            &probe,
            |_| Choice::Abort,
        );
        let mut asked = 0;
        let after_install = run_driver(
            &mut vm,
            &mut installed,
            tape_function(&a, "use"),
            &probe,
            |_| {
                asked += 1;
                match asked {
                    1 => Choice::Install(c.code_unit().expect("tape")),
                    _ => Choice::UseValue(vec![Value::I64(0)]),
                }
            },
        );
        (applied, after_install)
    });
    assert_eq!(
        outcomes[0], outcomes[1],
        "linked sends follow dynamic dispatch"
    );
    assert_eq!(outcomes[1], (vec![Value::I64(10)], vec![Value::I64(30)]));
}

/// `main` stops, and once a chooser has installed newer code and
/// retried it, returns that code's `probe`, which weighs a circle.
/// `weight` promises no range here.
const RANGED: &str = "define class <stop> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\nend;\n\
         define generic weight(s :: <shape>) => <integer>;\n\
         define method weight(s :: <circle>) => <integer>\n  1000\nend;\n\
         define function stop() => <integer>\n  signal(make(<stop>))\nend;\n\
         define function probe() => <integer>\n  weight(make(<circle>))\nend;\n\
         define function main() => <callable>\n  let x = stop();\n  probe\nend;\n\
         define function apply-it(f :: <callable>) => <integer>\n  f()\nend;";

/// [`RANGED`] edited so that `weight`, and `probe` with it, promise a
/// result from 0 to 100, and `main` no longer stops.
fn ranged_edit() -> String {
    let limited = "limited(<integer>, min: 0, max: 100)";
    RANGED
        .replace(
            "weight(s :: <shape>) => <integer>",
            &format!("weight(s :: <shape>) => {limited}"),
        )
        .replace(
            "weight(s :: <circle>) => <integer>\n  1000",
            &format!("weight(s :: <circle>) => {limited}\n  20"),
        )
        .replace("probe() => <integer>", &format!("probe() => {limited}"))
        .replace("let x = stop();\n  probe", "let x = 0;\n  probe")
}

/// Installs `a` in a new VM and runs its `main`, which stops; the
/// chooser installs `b` and retries `main`, which returns `b`'s `probe`.
fn probe_from_an_edit(
    a: &SessionArtifacts,
    b: &SessionArtifacts,
) -> (Vm<InterlokoHost>, Installed, Vec<Value>) {
    assert_eq!(a.diagnostics, Vec::new());
    assert_eq!(b.diagnostics, Vec::new());
    let tape = a.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let mut asked = 0;
    let probe = run_driver(
        &mut vm,
        &mut installed,
        tape_function(a, "main"),
        &[],
        |condition| {
            asked += 1;
            if asked == 1 {
                return Choice::Install(b.code_unit().expect("tape"));
            }
            assert!(condition.refused.is_none(), "{:?}", condition.refused);
            let main = condition
                .frames
                .iter()
                .find(|frame| frame.code.name.as_deref() == Some("main"))
                .expect("main waits");
            Choice::Retry {
                frame: main.frame.activation.clone(),
            }
        },
    );
    (vm, installed, probe)
}

#[test]
fn a_run_is_refused_when_its_entry_breaks_what_earlier_runs_code_relies_on() {
    // Run 1 installs B, whose `weight` promises a result from 0 to 100,
    // and returns B's `probe`, which was compiled against that promise.
    // Run 2 starts from A, whose `weight` returns 1000: B's `probe` would
    // return it as a value its own declared range excludes, unchecked
    // under `proved` (its sends' results are proved in range), so the
    // run is refused before anything runs.
    for policy in [lower::CodegenPolicy::Off, lower::CodegenPolicy::Proved] {
        let a = compile_under(RANGED, policy);
        let b = compile_under(&ranged_edit(), policy);
        let (mut vm, mut installed, probe) = probe_from_an_edit(&a, &b);
        let run = driver::run_installed(
            &mut vm,
            &mut installed,
            tape_function(&a, "apply-it"),
            &probe,
            TurnOptions::default(),
            &mut Scripted(|_: &UnhandledCondition<'_>| Choice::Abort),
        );
        let error = match run {
            Err(RunFailure::Link(error)) => error,
            other => panic!("{policy:?}: expected a refused run, got {other:?}"),
        };
        let driver::LinkError::EarlierCode { mismatch, .. } = &error else {
            panic!("{policy:?}: {error:?}");
        };
        assert_eq!(
            broken_contract(Some(mismatch)),
            (
                "weight".into(),
                ContractPosition::Result(0),
                "limited(<integer>, min: 0, max: 100)".into(),
                "<integer>".into()
            ),
            "{policy:?}"
        );
        assert_eq!(
            FunctionCallError::Link { error }.to_string(),
            "cannot link the program: cannot run over code an earlier run installed, \
                 which values from that run may still call: weight would return <integer> \
                 as result 1 where callers expect limited(<integer>, min: 0, max: 100)"
        );
    }
}

#[test]
fn earlier_runs_code_that_keeps_its_promises_runs_in_later_runs() {
    // B edits `weight`'s body within the same contract, so A can take
    // over from it: B's `probe` weighs with A's method again, linked or
    // dynamic, and its run may install C under it and retry its frame.
    let edit = |weight: &str, probe: &str| {
        RANGED
            .replace("<integer>\n  1000", &format!("<integer>\n  {weight}"))
            .replace(
                "probe() => <integer>\n  weight(make(<circle>))",
                &format!("probe() => <integer>\n  {probe}"),
            )
            .replace("let x = stop();\n  probe", "let x = 0;\n  probe")
    };
    let outcomes = [lower::CodegenPolicy::Off, lower::CodegenPolicy::Proved].map(|policy| {
        let a = compile_under(RANGED, policy);
        // B's `probe` stops after weighing; C's adds 5 instead.
        let b = compile_under(&edit("20", "weight(make(<circle>)) + stop()"), policy);
        let c = compile_under(&edit("30", "weight(make(<circle>)) + 5"), policy);
        assert_eq!(c.diagnostics, Vec::new());
        let (mut vm, mut installed, probe) = probe_from_an_edit(&a, &b);
        let mut asked = 0;
        let mut seen = None;
        let retried = run_driver(
            &mut vm,
            &mut installed,
            tape_function(&a, "apply-it"),
            &probe,
            |condition| {
                asked += 1;
                if asked == 1 {
                    return Choice::Install(c.code_unit().expect("tape"));
                }
                assert!(condition.refused.is_none(), "{:?}", condition.refused);
                let frame = condition
                    .frames
                    .iter()
                    .find(|frame| frame.code.name.as_deref() == Some("probe"))
                    .expect("B's probe waits");
                seen = Some(frame.code.clone());
                Choice::Retry {
                    frame: frame.frame.activation.clone(),
                }
            },
        );
        let seen = seen.expect("the chooser saw B's probe");
        assert_eq!(seen.func.unit.0, 1, "the frame runs B's code");
        assert_eq!(seen.current.map(|current| current.unit.0), Some(2));
        assert!(seen.is_retryable(), "{seen:?}");
        retried
    });
    assert_eq!(
        outcomes[0], outcomes[1],
        "linked sends follow dynamic dispatch"
    );
    assert_eq!(outcomes[1], vec![Value::I64(30 + 5)]);
}

#[test]
fn a_unit_without_contracts_cannot_take_over_or_be_taken_over() {
    // The edit makes `make-shape` return a <square>, which the waiting
    // `main` would read as a <circle>. Without contracts on either side
    // nothing says what `main` relies on, so the install is refused
    // rather than accepted unchecked.
    let new = SHAPES
        .replace("make(<circle>, radius: n)", "make(<square>, side: 40)")
        .replace("pause() + make-shape(3).radius", "pause()");
    let old = CompilerSession::compile_source("shapes.loko", SHAPES, RuntimeMode::CompileOnly);
    let new = CompilerSession::compile_source("shapes.loko", &new, RuntimeMode::CompileOnly);
    let uncontracted = |artifacts: &SessionArtifacts| {
        let code = artifacts.code_unit().expect("tape");
        Arc::new(CodeUnit {
            contracts: interloko_runtime::code::Contracts::default(),
            ..(*code).clone()
        })
    };
    let new_code = uncontracted(&new);
    assert!(
        new_code
            .check_replaces(&old.code_unit().expect("tape"))
            .is_err()
    );
    let old_code = uncontracted(&old);
    let refusal = new
        .code_unit()
        .expect("tape")
        .check_replaces(&old_code)
        .expect_err("nothing says what the old code relies on");
    assert_eq!(
        refusal,
        interloko_runtime::code::CodeMismatch::Uncontracted {
            definition: interloko_runtime::code::Definition::Generic(
                interloko_model::GenericFunctionId(0)
            ),
            name: "make-shape".into(),
        }
    );

    let mut asked = 0;
    let mut refused = None;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        match asked {
            1 => Choice::Install(Arc::clone(&new_code)),
            _ => {
                refused = condition.refused.cloned();
                Choice::UseValue(vec![Value::I64(0)])
            }
        }
    });
    let value = call_with_chooser(&old, &mut chooser);
    assert_eq!(
        refused.expect("refused").to_string(),
        "cannot replace running code: make-shape has no contract to compare, so what \
             code compiled against it relies on is unknown"
    );
    assert_eq!(value.expect("main finishes"), FunctionValue::Integer(3));
}

#[test]
fn code_another_install_put_in_the_vm_cannot_send_into_this_run() {
    // Two installs of the same program in one VM are unrelated: the
    // second's runs never compared anything with the first's code, so
    // the first's `probe`, passed in as an argument, may not send to the
    // second's methods. A linked send keeps following the first's own
    // links, which no run of the second repoints.
    let source = RANGED.replace("let x = stop();\n  probe", "let x = 0;\n  probe");
    let outcomes = [lower::CodegenPolicy::Off, lower::CodegenPolicy::Proved].map(|policy| {
        let a = compile_under(&source, policy);
        assert_eq!(a.diagnostics, Vec::new());
        let tape = a.tape.as_ref().expect("tape");
        let mut vm = Vm::new(
            InterlokoHost::new(tape.runtime().clone()),
            Limits::default(),
        );
        let mut first = driver::install(&mut vm, &tape.code).expect("installs");
        let probe = run_driver(&mut vm, &mut first, tape_function(&a, "main"), &[], |_| {
            Choice::Abort
        });
        let mut second = driver::install(&mut vm, &tape.code).expect("installs");
        driver::run_installed(
            &mut vm,
            &mut second,
            tape_function(&a, "apply-it"),
            &probe,
            TurnOptions::default(),
            &mut Scripted(|_: &UnhandledCondition<'_>| Choice::Abort),
        )
        .map(|outcome| outcome.outputs)
        .map_err(|failure| match failure {
            RunFailure::Control { fault, .. } => Some(fault),
            _ => None,
        })
    });
    assert_eq!(
        outcomes[0],
        Err(Some(ControlFault::ForeignCode {
            unit: execution_tape::value::UnitId(0)
        }))
    );
    assert_eq!(outcomes[1], Ok(vec![Value::I64(1000)]));
}

#[test]
fn code_another_compile_put_in_the_vm_cannot_send_inline() {
    // As above, but the second install is the same source compiled
    // again, a program of its own: the run answers sends inline, and
    // knows the first install's `probe` for foreign code by its program.
    let source = RANGED.replace("let x = stop();\n  probe", "let x = 0;\n  probe");
    let off = lower::CodegenPolicy::Off;
    let (a, b) = (compile_under(&source, off), compile_under(&source, off));
    let tape = a.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let mut first = driver::install(&mut vm, &tape.code).expect("installs");
    let probe = run_driver(&mut vm, &mut first, tape_function(&a, "main"), &[], |_| {
        Choice::Abort
    });
    let mut second =
        driver::install(&mut vm, &b.tape.as_ref().expect("tape").code).expect("installs");
    let fault = driver::run_installed(
        &mut vm,
        &mut second,
        tape_function(&b, "apply-it"),
        &probe,
        TurnOptions::default(),
        &mut Scripted(|_: &UnhandledCondition<'_>| Choice::Abort),
    )
    .map(|outcome| outcome.outputs)
    .map_err(|failure| match failure {
        RunFailure::Control { fault, .. } => Some(fault),
        _ => None,
    });
    assert_eq!(
        fault,
        Err(Some(ControlFault::ForeignCode {
            unit: execution_tape::value::UnitId(0)
        }))
    );
    assert_eq!(vm.host().send_cache(), None, "a failed run's sends end too");
}

/// A host wrapper that runs every import but the control requests
/// inline instead of asking the runtime which ones may.
struct EagerHost(InterlokoHost);

impl Host for EagerHost {
    fn call(
        &mut self,
        symbol: &str,
        sig_hash: SigHash,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        context: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        self.0.call(symbol, sig_hash, args, rets, context)
    }
    fn is_synchronous(&self, symbol: &str, _: SigHash) -> bool {
        !interloko_runtime::control::is_control_symbol(symbol)
    }
    fn object_key(&self, object: execution_tape::value::Obj) -> Option<u64> {
        self.0.object_key(object)
    }
    fn convert_object(
        &self,
        object: execution_tape::value::Obj,
        to: execution_tape::program::HostTypeId,
    ) -> Option<execution_tape::value::Obj> {
        self.0.convert_object(object, to)
    }
    fn object_bytes<R>(
        &self,
        object: execution_tape::value::Obj,
        read: impl FnOnce(Option<&[u8]>) -> R,
    ) -> R {
        self.0.object_bytes(object, read)
    }
}

impl RuntimeHost for EagerHost {
    fn with_runtime<R>(&mut self, f: impl FnOnce(&mut InterlokoHost) -> R) -> R {
        f(&mut self.0)
    }
}

#[test]
fn a_wrapper_that_runs_sends_inline_cannot_let_foreign_code_send() {
    // The same program installed twice, run through a wrapper that
    // runs the send inline where the runtime would have the driver
    // check it: the host still refuses the first install's `probe`.
    let source = RANGED.replace("let x = stop();\n  probe", "let x = 0;\n  probe");
    let artifacts = compile_under(&source, lower::CodegenPolicy::Off);
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        EagerHost(InterlokoHost::new(tape.runtime().clone())),
        Limits::default(),
    );
    let mut first = driver::install(&mut vm, &tape.code).expect("installs");
    let mut abort = Scripted(|_: &UnhandledCondition<'_>| Choice::Abort);
    let probe = driver::run_installed(
        &mut vm,
        &mut first,
        tape_function(&artifacts, "main"),
        &[],
        TurnOptions::default(),
        &mut abort,
    )
    .expect("main returns probe")
    .outputs;
    let mut second = driver::install(&mut vm, &tape.code).expect("installs");
    let fault = driver::run_installed(
        &mut vm,
        &mut second,
        tape_function(&artifacts, "apply-it"),
        &probe,
        TurnOptions::default(),
        &mut abort,
    )
    .map(|outcome| outcome.outputs)
    .map_err(|failure| match failure {
        RunFailure::Control { fault, .. } => Some(fault),
        _ => None,
    });
    assert_eq!(
        fault,
        Err(Some(ControlFault::ForeignCode {
            unit: execution_tape::value::UnitId(0)
        }))
    );
}

#[test]
fn installing_a_program_another_install_runs_makes_sends_yield() {
    // `x` is installed but never run; `z`, the same source compiled
    // again, runs and signals, and the chooser installs `x`'s code. The
    // VM now runs `x`'s program as a unit outside the run too, so the
    // rest of the run's sends yield for the driver's check, and still
    // select from the new unit: 10 + 10 + 0 + 10.
    let off = lower::CodegenPolicy::Off;
    let (x, z) = (
        compile_under(SEND_CACHE, off),
        compile_under(SEND_CACHE, off),
    );
    let tape = z.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    let x_code = x.code_unit().expect("tape");
    driver::install(&mut vm, &x_code).expect("installs");
    let mut installed = driver::install(&mut vm, &tape.code).expect("installs");
    let mut asked = 0;
    let mut caches = Vec::new();
    let outputs = run_driver(
        &mut vm,
        &mut installed,
        tape_function(&z, "main"),
        &[],
        |condition| {
            asked += 1;
            caches.push(
                condition
                    .runtime
                    .send_cache()
                    .map(|cache| (cache.newest.0, cache.inline)),
            );
            match asked {
                1 => Choice::Install(Arc::clone(&x_code)),
                _ => Choice::UseValue(vec![Value::I64(0)]),
            }
        },
    );
    assert_eq!(outputs, vec![Value::I64(30)]);
    assert_eq!(caches, [Some((1, true)), Some((2, false))]);
}

#[test]
fn a_run_of_a_program_installed_twice_checks_each_sender() {
    // With the same program installed twice, a program no longer names
    // its sender, so the second install's run has its sends yield to the
    // driver, which checks the sender's unit before the host answers.
    let artifacts = compile_under(SEND_CACHE, lower::CodegenPolicy::Off);
    let tape = artifacts.tape.as_ref().expect("tape");
    let mut vm = Vm::new(
        InterlokoHost::new(tape.runtime().clone()),
        Limits::default(),
    );
    driver::install(&mut vm, &tape.code).expect("installs");
    let mut second = driver::install(&mut vm, &tape.code).expect("installs");
    let mut inline = Vec::new();
    let outputs = run_driver(
        &mut vm,
        &mut second,
        tape_function(&artifacts, "main"),
        &[],
        |condition| {
            inline.push(condition.runtime.send_cache().map(|cache| cache.inline));
            Choice::UseValue(vec![Value::I64(0)])
        },
    );
    assert_eq!(outputs, vec![Value::I64(30)], "10 + 10 + 0 + 10");
    assert_eq!(inline, [Some(false)]);
}

#[test]
fn link_ids_do_not_depend_on_which_sends_exist() {
    // Dropping the only send of another method from `other` leaves
    // `main`, which sends to the <circle> method, byte for byte the same.
    let with = SEND_CACHE.replace(
        "define function main()",
        "define function other() => <integer>\n  weight(make(<shape>))\nend;\n\
             define function main()",
    );
    let without = SEND_CACHE.replace(
        "define function main()",
        "define function other() => <integer>\n  1\nend;\n\
             define function main()",
    );
    let bytes = |source: &str| {
        let artifacts = compile_under(source, lower::CodegenPolicy::Proved);
        assert_eq!(artifacts.diagnostics, Vec::new());
        let main = tape_function(&artifacts, "main");
        let code = artifacts.code_unit().expect("tape");
        let bytes = code
            .program
            .function(main)
            .expect("main has bytecode")
            .bytecode()
            .to_vec();
        (bytes, code.links.clone())
    };
    let (with_bytes, with_links) = bytes(&with);
    let (without_bytes, without_links) = bytes(&without);
    assert_ne!(
        with_links, without_links,
        "`other`'s send uses a link of its own"
    );
    assert_eq!(with_bytes, without_bytes);
}

/// `weight(<circle>)` returns its result boxed, as the generic does, so
/// sends call it directly.
const BOXED_WEIGHT: &str = "define class <too-heavy> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\nend;\n\
         define generic weight(s :: <shape>) => <object>;\n\
         define method weight(s :: <circle>) => <object>\n  10\nend;\n\
         define function check(w :: <integer>) => <integer>\n  if (w > 50) signal(make(<too-heavy>)) else w end\nend;\n\
         define function main() => <integer>\n  let c = make(<circle>);\n  as(<integer>, weight(c) + check(100) + weight(c))\nend;";

#[test]
fn a_linked_send_falls_back_to_the_dispatcher_when_the_new_method_converts() {
    // The replacement returns an unboxed <integer> where the generic
    // returns <object>, so a send can no longer call it directly: the
    // link must name the new dispatcher, which boxes the result.
    let proved = lower::CodegenPolicy::Proved;
    let original = compile_under(BOXED_WEIGHT, proved);
    let unboxed = compile_under(
        &BOXED_WEIGHT.replace(
            "weight(s :: <circle>) => <object>\n  10",
            "weight(s :: <circle>) => <integer>\n  20",
        ),
        proved,
    );
    assert_eq!(original.diagnostics, Vec::new());
    assert_eq!(unboxed.diagnostics, Vec::new());
    let plan = |artifacts: &SessionArtifacts| {
        artifacts.tape.as_ref().unwrap().code.dispatch[0]
            .as_ref()
            .expect("weight is selected in the runtime")
            .cases[0]
            .direct
    };
    assert!(plan(&original) && !plan(&unboxed));

    let mut asked = 0;
    let mut after = Vec::new();
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        assert!(condition.refused.is_none(), "{:?}", condition.refused);
        match asked {
            1 => Choice::Install(unboxed.code_unit().expect("tape")),
            _ => {
                after = condition.links.to_vec();
                Choice::UseValue(vec![Value::I64(0)])
            }
        }
    });
    let value = call_with_chooser(&original, &mut chooser).expect("use-value resumes");
    assert_eq!(value, FunctionValue::Integer(30));
    let old = after
        .iter()
        .find(|link| link.unit.0 == 0)
        .expect("the old unit's link");
    assert_eq!(old.target.unit.0, 1);
    assert!(
        matches!(
            old.definition,
            Some(interloko_runtime::code::Definition::Generic(_))
        ),
        "{old:?}"
    );
}

const BROKEN_WEIGHT: &str = "define class <broken> (<object>)\nend;\n\
         define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\nend;\n\
         define generic weight(s :: <shape>) => <integer>;\n\
         define method weight(s :: <circle>) => <integer>\n  signal(make(<broken>))\nend;\n\
         define function main() => <integer>\n  let c = make(<circle>);\n  weight(c) + weight(c)\nend;";

#[test]
fn a_method_reached_through_a_link_retries_with_the_new_code() {
    // The first linked send signals inside `weight`. The chooser installs
    // a fixed method and retries the method's frame, which runs the new
    // code; the second send then reaches it through the repointed link.
    let proved = lower::CodegenPolicy::Proved;
    let original = compile_under(BROKEN_WEIGHT, proved);
    let fixed = compile_under(
        &BROKEN_WEIGHT.replace("signal(make(<broken>))", "7"),
        proved,
    );
    assert_eq!(original.diagnostics, Vec::new());
    assert_eq!(fixed.diagnostics, Vec::new());
    assert!(
        original
            .dump_stage(DumpStage::Lowered)
            .contains("linked-send m0")
    );

    let mut asked = 0;
    let mut chooser = Scripted(|condition: &UnhandledCondition<'_>| {
        asked += 1;
        assert!(condition.refused.is_none(), "{:?}", condition.refused);
        match asked {
            1 => Choice::Install(fixed.code_unit().expect("tape")),
            2 => {
                let method = condition
                    .frames
                    .iter()
                    .find(|frame| {
                        matches!(
                            frame.code.definition,
                            Some(interloko_runtime::code::Definition::Method(_))
                        )
                    })
                    .expect("the weight method is suspended");
                assert!(method.code.is_retryable(), "{:?}", method.code);
                Choice::Retry {
                    frame: method.frame.activation.clone(),
                }
            }
            _ => Choice::Abort,
        }
    });
    let value = call_with_chooser(&original, &mut chooser).expect("the retry recovers");
    assert_eq!(value, FunctionValue::Integer(14));
    assert_eq!(asked, 2, "the second send reached the fixed method");
}

const PARKED_PROGRAM: &str = "define class <problem> (<object>)\nend;\n\
         define function one() => <integer>\n  1\nend;\n\
         define class <needy> (<problem>)\n  slot need :: <integer>;\nend;\n\
         define function twin(p :: <problem>) => <problem>\n  make(class-of(p))\nend;\n\
         define generic poke(x);\n\
         define method poke(x :: <integer>) => <integer>\n  x\nend;\n\
         define function no-method(n :: <integer>) => <integer>\n  \
         poke(if (n = 0) as(<object>, n) else as(<object>, \"other\") end)\nend;\n\
         define function trapped(n :: <integer>) => <boolean>\n  \
         instance?(twin(if (n = 0) make(<problem>) else make(<needy>, need: n) end), <needy>)\nend;\n\
         define function risky() => <integer>\n  signal(make(<problem>))\nend;\n\
         define function make-exit() => <callable>\n  block (out)\n    out\n  end\nend;\n\
         define function expired() => <integer>\n  \
         let stale :: <callable> = make-exit();\n  \
         let again :: <callable> = stale(stale);\n  42\nend;";

/// The VM `runtime` parked after its last call.
fn parked(runtime: &SessionRuntime) -> &ParkedVm {
    runtime.vm.as_ref().expect("the last call parked its VM")
}

/// Checks that `runtime` parked a VM a fresh one for `artifacts` would
/// match: their program as its only unit, and no aggregates.
fn assert_parked_fresh(runtime: &SessionRuntime, artifacts: &SessionArtifacts) {
    let parked = parked(runtime);
    let code = &artifacts.tape.as_ref().expect("tape").code;
    assert!(Arc::ptr_eq(parked.installed.code(), code));
    assert_eq!(parked.vm.units().len(), 1);
    assert_eq!(parked.vm.aggregates().len_u32(), 0);
}

#[test]
fn runtime_calls_share_one_vm_that_looks_fresh_to_each() {
    let artifacts =
        CompilerSession::compile_source("parked.loko", PARKED_PROGRAM, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    let mut runtime = artifacts.runtime().expect("tape is available");
    assert!(runtime.vm.is_none(), "the VM is built by the first call");
    let one = runtime.call_function(&artifacts, "one", &[], None);
    assert_eq!(one.expect("one runs").value, FunctionValue::Integer(1));
    assert_parked_fresh(&runtime, &artifacts);

    // Mark the parked VM, so later calls show whether they ran on it.
    let marked = Limits {
        fuel: Limits::default().fuel - 1,
        ..Limits::default()
    };
    runtime.vm.as_mut().expect("parked").vm.set_limits(marked);
    let on_marked = |runtime: &SessionRuntime| parked(runtime).vm.limits().fuel;

    // A trap, an abort and an unhandled condition each end their call
    // and leave the VM as reusable as a fresh one.
    let trapped = runtime.call_function(&artifacts, "trapped", &[FunctionValue::Integer(1)], None);
    assert!(matches!(trapped, Err(FunctionCallError::Trap { .. })));
    assert_parked_fresh(&runtime, &artifacts);
    // A failed send allocates its arguments' vector, the generic's
    // metaobject and the condition in the call's turn, which ends.
    let heap = runtime.heap_stats();
    let failed = runtime.call_function(&artifacts, "no-method", &[FunctionValue::Integer(1)], None);
    assert!(matches!(
        failed,
        Err(FunctionCallError::UnhandledCondition {
            no_applicable_method: Some(_),
            ..
        })
    ));
    assert_parked_fresh(&runtime, &artifacts);
    assert_eq!(runtime.heap_stats(), heap);
    let mut abort = Scripted(|_: &UnhandledCondition<'_>| Choice::Abort);
    let aborted = runtime.call_function_with(
        &artifacts,
        "risky",
        &[],
        None,
        CallServices {
            host_functions: None,
            chooser: Some(&mut abort),
        },
    );
    assert!(matches!(aborted, Err(FunctionCallError::Aborted { .. })));
    assert_parked_fresh(&runtime, &artifacts);
    let unhandled = runtime.call_function(&artifacts, "risky", &[], None);
    assert!(matches!(
        unhandled,
        Err(FunctionCallError::UnhandledCondition { .. })
    ));
    assert_parked_fresh(&runtime, &artifacts);

    // A closure returned from a call outlives the run as a VM aggregate;
    // parking drops it, so no call sees another's aggregates.
    let escaped = runtime.call_function(&artifacts, "make-exit", &[], None);
    assert!(matches!(
        escaped,
        Err(FunctionCallError::UnsupportedResult { .. })
    ));
    assert_parked_fresh(&runtime, &artifacts);
    // Exit points are run state: one that escaped its block is expired.
    let expired = runtime.call_function(&artifacts, "expired", &[], None);
    assert!(matches!(
        expired,
        Err(FunctionCallError::ExpiredExit { .. })
    ));
    assert_parked_fresh(&runtime, &artifacts);

    let one = runtime.call_function(&artifacts, "one", &[], None);
    assert_eq!(one.expect("one runs").value, FunctionValue::Integer(1));
    assert_eq!(on_marked(&runtime), Limits::default().fuel - 1);
}

const LIMITED_PROGRAM: &str = "\
define class <cell> (<object>)
  constant slot x :: <integer>, required-init-keyword: x:;
end;
define function down(n :: <integer>) => <integer>
  if (n = 0) 0 else 1 + down(n - 1) end
end;
define function reads(n :: <integer>) => <integer>
  let c = make(<cell>, x: 1);
  let total = 0;
  for (i from 0 below n) total := total + c.x end;
  total
end;";

fn trap_of(outcome: Result<FunctionCallOutcome, FunctionCallError>) -> Trap {
    match outcome {
        Err(FunctionCallError::Trap { trap, .. }) => trap.trap,
        other => panic!("expected a trap, found {other:?}"),
    }
}

fn overflowed(outcome: Result<FunctionCallOutcome, FunctionCallError>) -> bool {
    matches!(
        outcome,
        Err(FunctionCallError::UnhandledCondition { ref class, .. })
            if class == "<stack-overflow-error>"
    )
}

#[test]
fn run_limits_bound_call_depth_and_fuel_for_each_runtime() {
    let mut artifacts =
        CompilerSession::compile_source("limited.loko", LIMITED_PROGRAM, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    assert_eq!(artifacts.run_limits(), RunLimits::DEFAULT);
    let int = FunctionValue::Integer;

    // The defaults allow tens of thousands of frames.
    let mut runtime = artifacts.runtime().expect("tape is available");
    let deep = runtime.call_function(&artifacts, "down", &[int(50_000)], None);
    assert_eq!(deep.expect("recursion runs").value, int(50_000));

    // Limits set on a runtime apply to its next call, on the VM it kept.
    runtime.set_run_limits(RunLimits {
        max_call_depth: 1_000,
        ..RunLimits::DEFAULT
    });
    let shallow = runtime.call_function(&artifacts, "down", &[int(500)], None);
    assert_eq!(shallow.expect("within the depth").value, int(500));
    assert!(overflowed(runtime.call_function(
        &artifacts,
        "down",
        &[int(2_000)],
        None
    )));

    // Each slot read is a host call, charged as fuel: running out of
    // fuel ends the loop, and no separate count of host calls does.
    let fuel = 100_000;
    runtime.set_run_limits(RunLimits {
        fuel,
        ..RunLimits::DEFAULT
    });
    let reads = fuel / (runtime::HOST_CALL_FUEL + 1);
    let few = runtime.call_function(&artifacts, "reads", &[int(1_000)], None);
    assert_eq!(few.expect("within the fuel").value, int(1_000));
    let too_many = i64::try_from(reads).expect("small");
    assert!(matches!(
        trap_of(runtime.call_function(&artifacts, "reads", &[int(too_many)], None)),
        Trap::FuelExceeded
    ));

    // Artifacts' limits govern their own calls and the runtimes they make.
    artifacts.set_run_limits(RunLimits {
        max_call_depth: 1_000,
        ..RunLimits::DEFAULT
    });
    assert!(overflowed(artifacts.call_function(
        "down",
        &[int(2_000)],
        None
    )));
    let mut runtime = artifacts.runtime().expect("tape is available");
    assert_eq!(runtime.run_limits(), artifacts.run_limits());
    assert!(overflowed(runtime.call_function(
        &artifacts,
        "down",
        &[int(2_000)],
        None
    )));
}

#[test]
fn a_stack_overflow_handler_has_the_headroom_and_no_more() {
    let source = "\
define function forever(n :: <integer>) => <integer>
  1 + forever(n + 1)
end;
define function down(n :: <integer>) => <integer>
  if (n = 0) 0 else 1 + down(n - 1) end
end;
define function within(n :: <integer>) => <integer>
  handle forever(0) with restart e :: <stack-overflow-error> when down(n) = n => n end
end;
define function unwound(n :: <integer>) => <integer>
  block () forever(0) exception (e :: <stack-overflow-error>) down(n) end
end;
define function runaway() => <integer>
  handle forever(0) with restart e :: <stack-overflow-error> when forever(0) = 0 => 0 end
end;";
    let mut artifacts =
        CompilerSession::compile_source("headroom.loko", source, RuntimeMode::CompileOnly);
    assert_eq!(artifacts.diagnostics, Vec::new());
    artifacts.set_run_limits(RunLimits {
        max_call_depth: 500,
        ..RunLimits::DEFAULT
    });
    let int = FunctionValue::Integer;
    let headroom = i64::try_from(runtime::driver::STACK_OVERFLOW_HEADROOM).expect("small");
    // A handler's guard runs above the stack that ran out, which its
    // own calls may deepen by the headroom.
    let handled = artifacts.call_function("within", &[int(headroom - 10)], None);
    assert_eq!(handled.expect("the guard fits").value, int(headroom - 10));
    // A `block`'s exception clause runs once the block has exited, back
    // under the call depth, so it has the whole stack again.
    let unwound = artifacts.call_function("unwound", &[int(450)], None);
    assert_eq!(unwound.expect("the clause fits").value, int(450));
    // A guard that runs out of the headroom too traps: nothing signals
    // again until the stack is back under the call depth.
    let overflowed = artifacts.call_function("within", &[int(headroom + 10)], None);
    assert!(matches!(trap_of(overflowed), Trap::CallDepthExceeded));
    assert!(matches!(
        trap_of(artifacts.call_function("runaway", &[], None)),
        Trap::CallDepthExceeded
    ));
}

#[test]
fn a_session_compiles_artifacts_that_run_under_its_limits() {
    let source = format!("{LIMITED_PROGRAM}\ndefine function main() => <integer> down(2000) end;");
    let mut session = CompilerSession::new();
    let id = session.add_source("limited.loko", &source);
    let ran = session.compile(id, RuntimeMode::RunMain).expect("added");
    assert!(matches!(
        ran.runtime_result,
        Some(RuntimeResult::Returned(FunctionValue::Integer(2_000)))
    ));
    let limits = RunLimits {
        max_call_depth: 1_000,
        ..RunLimits::DEFAULT
    };
    session.set_run_limits(limits);
    assert_eq!(session.run_limits(), limits);
    let trapped = session.compile(id, RuntimeMode::RunMain).expect("added");
    assert_eq!(trapped.run_limits(), limits);
    assert!(matches!(
        trapped.runtime_result,
        Some(RuntimeResult::UnhandledCondition { ref class, .. })
            if class == "<stack-overflow-error>"
    ));

    // An incremental session reruns `main` when only its limits change.
    let mut incremental = IncrementalCompilerSession::new();
    let id = incremental.add_source("limited.loko", &source);
    let ran = incremental
        .compile(id, RuntimeMode::RunMain)
        .expect("added");
    assert!(matches!(
        ran.artifacts.runtime_result,
        Some(RuntimeResult::Returned(_))
    ));
    incremental.set_run_limits(limits);
    let trapped = incremental
        .compile(id, RuntimeMode::RunMain)
        .expect("added");
    assert!(matches!(
        trapped.artifacts.runtime_result,
        Some(RuntimeResult::UnhandledCondition { .. })
    ));
}

#[test]
fn runtime_vm_follows_the_artifacts_each_call_runs() {
    let compile = |result: i64| {
        CompilerSession::compile_source(
            "parked.loko",
            &format!("define function one() => <integer>\n  {result}\nend;"),
            RuntimeMode::CompileOnly,
        )
    };
    let (first, second) = (compile(1), compile(2));
    let mut runtime = first.runtime().expect("tape is available");
    for (artifacts, expected) in [(&first, 1), (&second, 2), (&first, 1)] {
        let outcome = runtime.call_function(artifacts, "one", &[], None);
        assert_eq!(
            outcome.expect("one runs").value,
            FunctionValue::Integer(expected)
        );
        assert_parked_fresh(&runtime, artifacts);
    }
}

#[test]
fn installed_code_runs_only_in_the_vm_that_installed_it() {
    let artifacts =
        CompilerSession::compile_source("parked.loko", PARKED_PROGRAM, RuntimeMode::CompileOnly);
    let tape = artifacts.tape.as_ref().expect("tape");
    let entry = tape.functions[0];
    let host = || InterlokoHost::new(tape.runtime().clone());
    let mut installer = Vm::new(host(), Limits::default());
    let mut installed = driver::install(&mut installer, &tape.code).expect("installs");
    let mut run = |vm: &mut Vm<InterlokoHost>| {
        driver::run_installed(
            vm,
            &mut installed,
            entry,
            &[],
            TurnOptions::default(),
            &mut ReportUnhandled,
        )
    };
    assert!(matches!(
        run(&mut Vm::new(host(), Limits::default())),
        Err(RunFailure::Link(driver::LinkError::NotInstalled))
    ));
    let outcome = run(&mut installer).expect("one runs");
    assert_eq!(outcome.outputs, vec![Value::I64(1)]);
}

#[test]
fn hot_swapped_code_does_not_outlive_its_call() {
    let (broken, fixed) = hot_swap_artifacts();
    let mut runtime = broken.runtime().expect("tape is available");
    let mut chooser = HotSwap {
        fixed: &fixed,
        asked: 0,
        superseded: Vec::new(),
    };
    let swapped = runtime.call_function_with(
        &broken,
        "main",
        &[],
        None,
        CallServices {
            host_functions: None,
            chooser: Some(&mut chooser),
        },
    );
    assert_eq!(
        swapped.expect("retry recovers").value,
        FunctionValue::Float(0.5)
    );
    // VM units are never removed, so the VM that took the fixed code is
    // not kept.
    assert!(runtime.vm.is_none());

    // The next call runs the artifacts as compiled, which signal.
    let unswapped = runtime.call_function(&broken, "main", &[], None);
    assert!(matches!(
        unswapped,
        Err(FunctionCallError::UnhandledCondition { .. })
    ));
    assert_parked_fresh(&runtime, &broken);
}
