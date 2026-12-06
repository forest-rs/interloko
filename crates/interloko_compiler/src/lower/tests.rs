use core::fmt;

use super::*;
use crate::{ast, grammar_frontend, identity::SourceFileId};
use interloko_runtime as runtime;

fn lower_source(source: &str) -> Module {
    let tree = grammar_frontend::parse_file(SourceFileId::ANONYMOUS, source).syntax;
    let ast = ast::lower(&tree);
    let sem = sem::lower(&ast);
    lower_unoptimized(&sem).expect("lowering should succeed")
}

/// Lowers `sem` as [`CodegenPolicy::Off`] does, without typing facts.
fn lower_unoptimized(sem: &sem::Module) -> Result<Module, LowerError> {
    let typing = typing::analyze(sem, typing::TypingConfig::default());
    lower(sem, &typing, CodegenPolicy::Off)
}

fn runtime_class<'a>(module: &'a Module, name: &str) -> &'a runtime::RuntimeClass {
    module
        .runtime
        .classes
        .iter()
        .find(|class| class.name == name)
        .unwrap_or_else(|| panic!("missing runtime class {name}"))
}

#[test]
fn loko_trap_codes_round_trip_and_are_distinct() {
    for (index, trap) in LokoTrap::ALL.iter().copied().enumerate() {
        assert_eq!(LokoTrap::from_code(trap.code()), Some(trap));
        assert!(
            LokoTrap::ALL[..index]
                .iter()
                .all(|earlier| earlier.code() != trap.code())
        );
    }
    assert_eq!(LokoTrap::from_code(0), None);
}

#[test]
fn lowers_direct_calls_arithmetic_and_locals() {
    let module = lower_source(
        "define function add(a :: <integer>, b :: <integer>)\n  let c = a + b;\n  c\nend;\n\
             define function main()\n  add(40, 2)\nend;",
    );
    assert_eq!(module.functions.len(), 2);
    assert_eq!(module.main, Some(FunctionId(1)));
    let dump = module.dump();
    assert!(dump.contains("local l2 c = %r3: i64"));
    assert!(dump.contains("%r3, %r4 = i64.add_ovf %r1, %r2"));
    assert!(dump.contains("br %r4, bb1, bb2"));
    assert!(dump.contains("signal type-error.overflow <integer> at typing:def"));
    assert!(dump.contains("call l0(%r1, %r2)"));
}

#[test]
fn lowers_known_callable_value_calls_to_existing_calls() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
             define function inc(x)\n  x + 1\nend;\n\
             define function main()\n  let f = inc;\n  let g = area;\n  (f)(2) + (g)(make(<circle>, radius: 3))\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("fn l0 inc"));
    assert!(dump.contains("fn l1 main"));
    assert!(dump.contains("callable.new l"));
    assert!(dump.contains("call.indirect"));
    assert!(dump.contains("call l3("));
    assert!(dump.contains("local l0 f"));
    assert!(dump.contains("local l1 g"));
}

#[test]
fn interns_callable_signatures_separately_from_function_targets() {
    let module = lower_source(
        "define function inc(x :: <integer>)\n  x + 1\nend;\n\
             define function dec(x :: <integer>)\n  x - 1\nend;\n\
             define function main()\n  let f = inc;\n  let g = dec;\n  (f)(2) + (g)(2)\nend;",
    );

    assert!(module.call_sigs.contains(&CallableSignature {
        params: vec![ValueKind::I64],
        rets: vec![ValueKind::I64],
        keywords: Vec::new(),
        rest: false,
    }));
    assert_eq!(
        module.call_sigs[0],
        CallableSignature {
            params: vec![ValueKind::I64],
            rets: vec![ValueKind::I64],
            keywords: Vec::new(),
            rest: false,
        }
    );
    assert_eq!(
        module.functions[2].locals[0].kind,
        ValueKind::Closure(Some(CallableSigId(0)))
    );
    assert_eq!(
        module.functions[2].locals[1].kind,
        ValueKind::Closure(Some(CallableSigId(0)))
    );
    let dump = module.dump();
    assert!(dump.contains("callable.new l3"));
    assert!(dump.contains("callable.new l4"));
}

#[test]
fn lowers_a_blocks_own_exit_calls_as_throws() {
    // `return` called in its block's body throws to the block itself;
    // handed to `deliver` it is a callable value, entered through its
    // exit procedure.
    let module = lower_source(
        "define function deliver(f :: <callable>, n :: <integer>) => <integer>\n  f(n)\nend;\n\
             define function pick(n :: <integer>) => <integer>\n  \
               block (return)\n    if (n > 3) return(n) + 1 else deliver(return, 7) end\n  end\nend;",
    );
    let function = |name: &str| {
        module
            .functions
            .iter()
            .find(|function| function.name == name)
            .expect("function was lowered")
    };
    let calls_through = |function: &Function, local: &str| {
        let reg = function
            .locals
            .iter()
            .find(|candidate| candidate.name == local)
            .expect("local")
            .reg;
        function
            .instructions
            .iter()
            .any(|instr| matches!(instr, Instr::OpenCallable { callable, .. } if *callable == reg))
    };
    let pick = function("pick");
    assert!(!calls_through(pick, "return"));
    assert_eq!(
        pick.instructions
            .iter()
            .filter(|instr| matches!(
                instr,
                Instr::Throw {
                    tag: ControlTag::Exit(_),
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(calls_through(function("deliver"), "f"));
}

#[test]
fn lowers_runtime_callable_parameter_call_to_indirect_call() {
    let module = lower_source(
        "define function inc(x :: <integer>)\n  x + 1\nend;\n\
             define function callit(f :: <callable>) => <integer>\n  f(41)\nend;\n\
             define function main()\n  callit(inc)\nend;",
    );

    assert!(module.call_sigs.contains(&CallableSignature {
        params: vec![ValueKind::I64],
        rets: vec![ValueKind::I64],
        keywords: Vec::new(),
        rest: false,
    }));
    assert_eq!(module.functions[1].params[0].kind, ValueKind::Closure(None));
    let dump = module.dump();
    assert!(dump.contains("fn l1 callit(%r1 f: callable) -> i64"));
    // A call whose shape matches the value's typed entry calls it as it
    // is; any other crosses boxed, and its result is unboxed where it
    // lands.
    assert!(dump.contains("%r4, _, %r5 = callable.open %r1"));
    assert!(dump.contains("%r3 = call.indirect %r4(%r2): i64"));
    // A call passing no keywords keeps the plain boxed callable ABI,
    // once the shape says the value takes one argument; one taking
    // another number signals instead.
    assert!(dump.contains("%r10 = box.any %r2: i64"));
    assert!(dump.contains("%r13 = u64.and %r9, %r12"));
    assert!(dump.contains("%r11 = call.indirect %r8(%r10): any"));
    assert!(dump.contains("%r16 = u64.field %r9 >> 47 & 0xff"));
    assert!(dump.contains("%r18 = make <argument-count-error>(%r16, %r17)"));
    assert!(dump.contains("%r11 = condition.signal %r18"));
    assert!(dump.contains("unbox <integer>, %r11: i64 else type-error.cast <integer>"));
    assert!(!dump.contains("array.new"));
    assert!(dump.contains("callable.new l3 boxed l4"));
    assert!(dump.contains("fn l3 inc#closure(%r1 $env: agg, %r2 arg0: i64) -> i64"));
    assert!(dump.contains("fn l4 inc#closure#boxed(%r1 $env: agg, %r2 arg0: any) -> any"));
    assert!(dump.contains("unbox <integer>, %r2: i64 else type-error.entry <integer>"));
}

#[test]
fn a_rest_value_takes_its_arguments_in_one_vector() {
    let module = lower_source(
        "define function count(a, #rest xs) => <integer>\n  size(xs)\nend;\n\
             define function callit(f :: <callable>) => <integer>\n  \
               let r :: <integer> = f(1, 2);\n  r\nend;\n\
             define function main() => <integer>\n  callit(count) + count(1, 2, 3)\nend;",
    );
    let dump = module.dump();
    // The function takes its rest parameter as a vector, which a direct
    // call makes.
    assert!(dump.contains("fn l0 count(%r1 a: any, %r2 xs: object(<vector>)) -> i64"));
    assert!(dump.contains("literal.vector <vector>"));
    // Its value's boxed entry takes the count and a vector of every
    // argument, signals for too few, and splits off the required ones.
    assert!(dump.contains(
            "count#closure#boxed(%r1 $env: agg, %r2 $count: i64, %r3 $arguments: object(<vector>)) -> any"
        ));
    assert!(dump.contains("<argument-count-error>"));
    assert!(dump.contains("runtime.vector-element(%r3,"));
    assert!(dump.contains("runtime.vector-tail(%r3,"));
    // An untyped call tests the shape for `#rest`, since the program has
    // a value taking it.
    assert!(dump.contains("u64.and"));
    let shape = module
        .functions
        .iter()
        .flat_map(|function| &function.instructions)
        .find_map(|instr| match instr {
            Instr::CallableNew { shape, .. } => Some(*shape),
            _ => None,
        })
        .expect("a callable value");
    assert_ne!(shape & REST_SHAPE, 0);
}

#[test]
fn lowers_slot_getter_value_call_to_a_send() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  let getter = radius;\n  (getter)(make(<circle>, radius: 3))\nend;",
    );

    // The getter is a generic: its value is the generic's, applying it
    // sends, and its method reads the slot.
    let dump = module.dump();
    assert!(dump.contains("fn l0 main"));
    assert!(dump.contains("radius#closure"));
    assert!(dump.contains("local l0 getter"));
    assert!(dump.contains("callable.new l"));
    assert!(dump.contains("guarded-send g1"));
    assert!(dump.contains("radius#method1(%r1 object: object(<circle>))"));
    assert!(dump.contains("slot.read %r1, <circle>.radius: i64"));
}

#[test]
fn lowers_generic_dispatch_object_construction_and_slots() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
             define function main()\n  area(make(<circle>, radius: 10))\nend;",
    );
    assert_eq!(module.functions.len(), 5);
    assert_eq!(module.main, Some(FunctionId(0)));
    let dump = module.dump();
    // A class literal's `make` names its class without reading the
    // class's metaobject.
    assert!(!dump.contains("runtime.class-object"));
    assert!(dump.contains("make <circle>(%r"));
    assert!(dump.contains("slot.read %r1, <circle>.radius: i64"));
    assert!(dump.contains("area#dispatch(%r1 x: object) -> i64"));
    assert!(dump.contains("class_of %r1"));
    assert!(dump.contains("br %r"));
}

#[test]
fn lowers_parent_dispatch_as_applicable_to_child_classes() {
    let module = lower_source(
        "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 3;\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 4;\nend;\n\
             define generic score(x :: <shape>) => <integer>;\n\
             define method score(s :: <shape>) => <integer>\n  s.size\nend;\n\
             define function main()\n  score(make(<circle>))\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("score#dispatch(%r1 x: object(<shape>)) -> i64"));
    assert!(dump.contains("const.u64 1"));
    assert!(dump.contains("call l1(%r1)"));
}

#[test]
fn lowers_object_construction_in_initialization_plan_order() {
    let module = lower_source(
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<point>, x: 7).y\nend;",
    );
    let main = module
        .function(module.main.expect("main should exist"))
        .expect("main should be lowered");
    let make = main
        .instructions
        .iter()
        .find_map(|instr| {
            if let Instr::MakeObject { class, fields, .. } = instr {
                Some((*class, fields.as_slice()))
            } else {
                None
            }
        })
        .expect("make should be lowered");

    assert_eq!(make.0, sem::ClassId(2));
    assert_eq!(make.1.len(), 2);
    assert_eq!(const_i64(main, make.1[0]), Some(7));
    assert_eq!(const_i64(main, make.1[1]), Some(2));
}

#[test]
fn lowers_typed_generic_contracts_and_boxes_dispatcher_results() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic keep(x :: <object>) => <object>;\n\
             define method keep(c :: <circle>) => <circle>\n  c\nend;\n\
             define function main()\n  let ignored = keep(make(<circle>, radius: 5));\n  42\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("fn l1 keep#method0(%r1 c: object(<circle>)) -> object(<circle>)"));
    assert!(dump.contains("keep#dispatch(%r1 x: object) -> any"));
    assert!(dump.contains("box.any"));
}

#[test]
fn lowers_typed_runtime_slot_reads() {
    let module = lower_source(
        "define class <flag> (<object>)\n  slot valid? :: <boolean>;\nend;\n\
             define function main()\n  if (make(<flag>, valid?: #t).valid?) 1 else 0 end\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("make <flag>(%r"));
    assert!(dump.contains("slot.read %r"));
    assert!(dump.contains("<flag>.valid?: bool"));
}

#[test]
fn lowers_object_top_slots_with_boxing() {
    let module = lower_source(
        "define class <box> (<object>)\n  slot value;\nend;\n\
             define function main()\n  make(<box>, value: 7).value\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("box.any"));
    assert!(dump.contains("<box>.value: any"));
    assert_eq!(
        runtime_class(&module, "<box>").slots[0].kind,
        runtime::ValueKind::Any
    );
}

#[test]
fn lowers_known_class_objects_to_metaobjects() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function circle-class()\n  <circle>\nend;\n\
             define function main()\n  let klass = circle-class();\n  make(klass, radius: 9).radius\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("fn l0 circle-class() -> class(<circle>)"));
    assert!(dump.contains("runtime.class-object"));
    assert!(dump.contains("call l0()"));
    assert!(dump.contains("make <circle>"));
}

#[test]
fn lowers_class_of_to_existing_class_id_operation() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  let c = make(<circle>, radius: 1);\n  let klass = class-of(c);\n  make(klass, radius: 10).radius\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("class_of"));
    assert!(dump.contains("local l1 klass = %r"));
    assert!(dump.contains("class(<circle>)"));
}

#[test]
fn lowers_typed_direct_function_signatures() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function pass(c :: <circle>) => <circle>\n  c\nend;\n\
             define function circle-class() => class <circle>\n  <circle>\nend;\n\
             define function build(klass :: class <circle>, radius :: <integer>) => <circle>\n  make(klass, radius: radius)\nend;\n\
             define function main()\n  build(circle-class(), pass(make(<circle>, radius: 5)).radius).radius\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("fn l0 pass(%r1 c: object(<circle>)) -> object(<circle>)"));
    assert!(dump.contains("fn l1 circle-class() -> class(<circle>)"));
    assert!(dump.contains("klass: class(<circle>)"));
    assert!(dump.contains("make <circle>"));
}

#[test]
fn lowers_object_top_function_boundaries_with_boxing() {
    let module = lower_source(
        "define function hold(x :: <object>) => <object>\n  x\nend;\n\
             define function number-object() => <object>\n  7\nend;\n\
             define function main()\n  let ignored = hold(7);\n  let also = number-object();\n  42\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("fn l0 hold(%r1 x: any) -> any"));
    assert!(dump.contains("fn l1 number-object() -> any"));
    assert!(dump.matches("box.any").count() >= 2);
}

#[test]
fn lowers_instance_tests_casts_and_refined_locals() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function radius-or-zero(x :: <object>) => <integer>\n  if (instance?(x, <circle>)) x.radius else 0 end\nend;\n\
             define function main()\n  radius-or-zero(make(<circle>, radius: 8))\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("instance? %r1: any, <circle>"));
    assert!(dump.contains("as <circle>, %r1: any"));
    assert!(dump.contains("slot.read"));
}

#[test]
fn lowers_booleans_comparisons_and_if_join() {
    let module = lower_source(
        "define function check()\n  #t\nend;\n\
             define function main()\n  if (10 < 20) 1 else 2 end\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("fn l0 check() -> bool"));
    assert!(dump.contains("const.bool true"));
    assert!(dump.contains("i64.lt"));
    assert!(dump.contains("br "));
    assert!(dump.contains("jmp bb"));
    // Each branch writes its value straight into the join's register.
    assert!(dump.contains("%r5 = const.i64 1"), "{dump}");
    assert!(dump.contains("%r5 = const.i64 2"), "{dump}");
}

#[test]
fn loops_make_constants_once_and_write_results_where_they_go() {
    // `256` and `1` are made once, before the loop's head; `i := i + 1`
    // writes `i` itself; and the `if` without an `else` branches past
    // its empty arm to the join's own target.
    let module = lower_with_policy(
        "define function main() => <integer>\n  let total = 0;\n  let i = 0;\n  \
             while (i < 256)\n    if (i = 7) total := total + i end;\n    i := i + 1\n  end;\n  \
             total\nend;",
        CodegenPolicy::Proved,
    );
    let dump = module.dump();
    let head = dump.find("bb1:").expect("the loop's head");
    for constant in ["const.i64 256", "const.i64 1 "] {
        assert!(
            dump.find(constant).is_some_and(|at| at < head),
            "{constant} is made inside the loop:\n{dump}"
        );
    }
    let step = dump
        .lines()
        .find(|line| line.contains("i64.add ") && !line.contains("ovf"))
        .unwrap_or_else(|| panic!("no unchecked step:\n{dump}"));
    let i = dump
        .lines()
        .find(|line| line.trim_start().starts_with("local l1 i = "))
        .and_then(|line| line.split(" = ").nth(1))
        .and_then(|rest| rest.split(':').next())
        .expect("i's register");
    assert!(
        step.trim_start().starts_with(&format!("{i} = ")),
        "{step}\n{dump}"
    );
}

#[test]
fn lowers_signal_handle_and_restart_join() {
    let module = lower_source(
        "define class <bad> (<object>)\n  slot fallback :: <integer>;\nend;\n\
             define function main()\n  handle signal(make(<bad>, fallback: 42)) with restart e :: <bad> e.fallback end\nend;",
    );

    let dump = module.dump();
    assert!(dump.contains("make <bad>(%r"));
    assert!(dump.contains("jmp bb0"));
    assert!(dump.contains("local l0 e = %r"));
    assert!(dump.contains("slot.read %r"));
    assert!(dump.contains("<bad>.fallback"));
    assert!(dump.contains(" = mov "));
}

#[test]
fn joins_lower_at_the_kind_semantic_analysis_gave_them() {
    // Each branch is a `<shape>` after its cast, but holds a different
    // subclass; the `if`, the `handle` and the `block` all produce the
    // `<shape>` semantic analysis joined them at.
    let module = lower_source(
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define class <square> (<shape>)\nend;\n\
             define class <oops> (<object>)\nend;\n\
             define function by-if(c :: <boolean>)\n  \
               if (c) as(<shape>, make(<circle>)) else as(<shape>, make(<square>)) end\nend;\n\
             define function by-handle(c :: <boolean>)\n  \
               handle if (c) signal(make(<oops>)) else make(<circle>) end\n  \
               with restart e :: <oops> as(<shape>, make(<square>)) end\nend;\n\
             define function by-block(c :: <boolean>) => <shape>\n  \
               block (return) if (c) return(make(<square>)) else make(<circle>) end end\nend;",
    );

    for name in ["by-if", "by-handle", "by-block"] {
        let function = module
            .functions
            .iter()
            .find(|function| function.name == name)
            .expect("function was lowered");
        assert_eq!(
            function.ret,
            ValueKind::Object(Some(sem::ClassId(1))),
            "{name}"
        );
        // Every branch is statically a `<shape>`: no runtime cast.
        assert!(
            !function
                .instructions
                .iter()
                .any(|instr| matches!(instr, Instr::CastObject { .. })),
            "{name}"
        );
    }
}

#[test]
fn internal_lowering_failures_report_the_definition_as_a_diagnostic() {
    let tree = grammar_frontend::parse_file(
        SourceFileId::ANONYMOUS,
        "define function main()\n  if (#t) 1 else 2 end\nend;",
    )
    .syntax;
    let mut sem = sem::lower(&ast::lower(&tree));
    // Semantic analysis guarantees a boolean condition; break that.
    let main = &mut sem.functions[0];
    let main_span = main.span;
    let sem::Expr::If { condition, .. } = &mut main.body.result else {
        panic!("main is an if");
    };
    let span = condition.span();
    **condition = sem::Expr::ConstI64 { value: 1, span };

    let error = lower_unoptimized(&sem).expect_err("an integer condition cannot lower");
    assert_eq!(
        error,
        LowerError::InvalidSemantic {
            message: "if condition is not bool".into(),
            span: Some(main_span),
        }
    );
    let diagnostic = error.diagnostic().expect("an internal failure is reported");
    assert!(diagnostic.is_error());
    assert_eq!(diagnostic.code, DiagnosticCode::LowerInvalidSemantic);
    assert_eq!(diagnostic.span, main_span);
    assert_eq!(
        diagnostic.args,
        vec![DiagnosticArg::text("detail", "if condition is not bool")]
    );
    assert_eq!(
        LowerError::Diagnostics {
            diagnostics: Vec::new()
        }
        .diagnostic(),
        None
    );
}

/// Lowers `source` under `policy`, with its typing checked.
fn lower_with_policy(source: &str, policy: CodegenPolicy) -> Module {
    let tree = grammar_frontend::parse_file(SourceFileId::ANONYMOUS, source).syntax;
    let sem = sem::lower(&ast::lower(&tree));
    assert_eq!(sem.diagnostics, Vec::new());
    let typing = typing::analyze(&sem, typing::TypingConfig::default());
    lower(&sem, &typing, policy).expect("lowering should succeed")
}

fn function_dump(module: &Module, name: &str) -> String {
    let function = module
        .functions
        .iter()
        .find(|function| function.name == name)
        .unwrap_or_else(|| panic!("no function {name}"));
    struct Dump<'a>(&'a Module, &'a Function);
    impl fmt::Display for Dump<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.fmt_function(f, self.1)
        }
    }
    format!("{}", Dump(module, function))
}

/// Small integers whose sums typing proves fit, a proved cast and a
/// decided `instance?` test.
const PROVABLE: &str = "define class <shape> (<object>)\nend;\n\
        define class <circle> (<shape>)\nend;\n\
        define function area(c :: <circle>) => <integer>\n  3\nend;\n\
        define function main() => <integer>\n  \
          let s :: <shape> = make(<circle>);\n  \
          let n :: <integer> = 4;\n  \
          if (instance?(s, <circle>)) (n + 1) + area(as(<circle>, s)) else 0 end\nend;";

#[test]
fn off_lowering_reads_no_typing_fact() {
    let off = lower_with_policy(PROVABLE, CodegenPolicy::Off);
    assert_eq!(off.check_codegen, Vec::new());
    let main = function_dump(&off, "main");
    assert!(main.contains("instance?"), "{main}");
    assert!(main.contains(" = as <circle>"), "{main}");
    assert_eq!(main.matches("i64.add_ovf").count(), 2, "{main}");
}

#[test]
fn proved_lowering_drops_what_typing_proved_and_records_it() {
    let proved = lower_with_policy(PROVABLE, CodegenPolicy::Proved);
    let main = function_dump(&proved, "main");
    assert!(!main.contains("instance?"), "{main}");
    assert!(!main.contains(" = as "), "{main}");
    // `n + 1` cannot overflow; adding `area`'s result still may.
    assert!(main.contains("= i64.add %r"), "{main}");
    assert_eq!(main.matches("i64.add_ovf").count(), 1, "{main}");
    let mut codegen = proved
        .check_codegen
        .iter()
        .map(|record| (record.site.0, record.codegen))
        .collect::<Vec<_>>();
    codegen.sort_by_key(|(site, _)| *site);
    // s0 is the test and s1 `n + 1`. s2, the cast, was a no-op without
    // typing too: the cast lowering drops is the one at the read of `s`
    // that sem refined to <circle>, which has no site. s3, the outer
    // sum, keeps its check.
    assert_eq!(
        codegen,
        [(0, CheckCodegen::Elided), (1, CheckCodegen::Specialized)]
    );
    let owner = proved.check_codegen[0].owner;
    assert_eq!(
        proved.check_codegen(owner, sem::SiteId(1)),
        CheckCodegen::Specialized
    );
    assert_eq!(
        proved.check_codegen(owner, sem::SiteId(3)),
        CheckCodegen::Kept
    );
}

#[test]
fn proved_lowering_without_typing_lowers_as_off() {
    let tree = grammar_frontend::parse_file(SourceFileId::ANONYMOUS, PROVABLE).syntax;
    let sem = sem::lower(&ast::lower(&tree));
    let mut typing = typing::analyze(&sem, typing::TypingConfig::default());
    typing.status = typing::TypingStatus::BlockedBySemanticDiagnostics { count: 1 };
    let blocked = lower(&sem, &typing, CodegenPolicy::Proved).expect("lowers");
    assert_eq!(blocked, lower_with_policy(PROVABLE, CodegenPolicy::Off));
}

#[test]
fn a_slot_default_closure_is_typed_once() {
    // A slot default runs as code of its own, so its closure is created
    // in one place, however many `make`s take the default, and is
    // specialized as the same closure written in a function body is.
    let source = "define class <box> (<object>)\n  \
              slot f :: <callable>, init-value: method (x :: <integer>) => <integer>\n    \
                if (x < 10) if (x > 0) x + 1 else 0 end else 0 end\n  end;\n\
            end;\n\
            define function one() => <box>\n  make(<box>)\nend;\n\
            define function two() => <box>\n  make(<box>)\nend;\n\
            define function own() => <callable>\n  \
              method (x :: <integer>) => <integer>\n    \
                if (x < 10) if (x > 0) x + 1 else 0 end else 0 end\n  end\nend;";
    let proved = lower_with_policy(source, CodegenPolicy::Proved);
    let closures = proved
        .functions
        .iter()
        .filter(|function| matches!(function.kind, FunctionKind::Closure(_)))
        .map(|function| function_dump(&proved, &function.name))
        .collect::<Vec<_>>();
    assert_eq!(closures.len(), 2);
    for closure in &closures {
        assert!(!closure.contains("i64.add_ovf"), "{closure}");
    }
}

#[test]
fn numeric_dispatch_runs_the_selected_method_inline() {
    let source = "define function main() => <integer>\n  \
            as(<integer>, as(<object>, 20) + 1)\nend;";
    let off = function_dump(&lower_with_policy(source, CodegenPolicy::Off), "main");
    assert!(off.contains("guarded-send"), "{off}");
    let proved_module = lower_with_policy(source, CodegenPolicy::Proved);
    let proved = function_dump(&proved_module, "main");
    assert!(!proved.contains("guarded-send"), "{proved}");
    // Only the retry region calls indirectly.
    assert_eq!(proved.matches("call.indirect").count(), 1, "{proved}");
    assert!(proved.contains("i64.add_ovf"), "{proved}");
    // The literal's box is unboxed straight back, so neither is left.
    assert!(!proved.contains("box.any"), "{proved}");
    assert!(!proved.contains("unbox"), "{proved}");
    assert!(
        proved_module
            .check_codegen
            .iter()
            .any(|record| record.codegen == CheckCodegen::Inlined)
    );
}

#[test]
fn a_scalar_instance_test_unboxes_its_local_once() {
    let source = "define function poly(x :: <object>) => <integer>\n  \
            if (instance?(x, <integer>)) x * x + x else 0 end\nend;\n\
            define function main() => <integer>\n  poly(6)\nend;";
    for policy in [CodegenPolicy::Off, CodegenPolicy::Proved] {
        let poly = function_dump(&lower_with_policy(source, policy), "poly");
        assert_eq!(poly.matches("unbox <integer>").count(), 1, "{poly}");
        assert!(poly.contains("i64.mul_ovf"), "{poly}");
        assert!(poly.contains("i64.add_ovf"), "{poly}");
        assert!(!poly.contains("select-method"), "{poly}");
        assert!(!poly.contains("box.any"), "{poly}");
    }
}

#[test]
fn a_refined_local_unboxes_only_where_it_is_read_and_reboxes_to_its_box() {
    let source = "define function keep(y :: <object>) => <object>\n  y\nend;\n\
            define function unread(x :: <object>) => <integer>\n  \
            if (instance?(x, <integer>)) 1 else 0 end\nend;\n\
            define function both(x :: <object>) => <object>\n  \
            if (instance?(x, <double-float>)) keep(x + 1.0) + keep(x) else x end\nend;\n\
            define function main() => <integer>\n  unread(2)\nend;";
    let module = lower_with_policy(source, CodegenPolicy::Proved);
    let unread = function_dump(&module, "unread");
    assert!(!unread.contains("unbox"), "{unread}");
    // `keep(x)` passes the box `x` arrived in: the parameter register.
    let both = function_dump(&module, "both");
    assert_eq!(
        both.matches("unbox <double-float>, %r1").count(),
        1,
        "{both}"
    );
    assert!(both.contains("call l0(%r1)"), "{both}");
}

#[test]
fn a_chain_of_proved_numeric_sends_boxes_only_at_its_end() {
    let source = "define function main() => <integer>\n  \
            as(<integer>, (as(<object>, 20) + 1) + 2)\nend;";
    let proved = function_dump(&lower_with_policy(source, CodegenPolicy::Proved), "main");
    assert!(!proved.contains("select-method"), "{proved}");
    assert_eq!(proved.matches("i64.add_ovf").count(), 2, "{proved}");
    // The sums pass from one send to the next, and to the `as`, as
    // `i64`s. `as(<object>, 20)` and the `as`'s hidden local box, but
    // each box is unboxed straight after, so neither is left.
    assert_eq!(proved.matches("box.any").count(), 0, "{proved}");
    assert_eq!(proved.matches("unbox").count(), 0, "{proved}");
}

fn const_i64(function: &Function, reg: Reg) -> Option<i64> {
    function.instructions.iter().find_map(|instr| match instr {
        Instr::ConstI64 { dst, value, .. } if *dst == reg => Some(*value),
        _ => None,
    })
}
