use super::*;
use crate::{ast, grammar_frontend};

fn lower_source(source: &str) -> Module {
    let tree = grammar_frontend::parse_file(SourceFileId::ANONYMOUS, source).syntax;
    let ast = ast::lower(&tree);
    lower(&ast)
}

/// Check-site ids in `tree`. Every site field follows its operands, so
/// `Debug` lists them in evaluation order.
fn sites(tree: &impl core::fmt::Debug) -> Vec<u32> {
    let text = format!("{tree:?}");
    text.split("SiteId(")
        .skip(1)
        .map(|rest| rest[..rest.find(')').expect("id")].parse().expect("id"))
        .collect()
}

/// Closures created directly or transitively in `tree`, in order.
fn closure_ids(tree: &impl core::fmt::Debug) -> Vec<usize> {
    let text = format!("{tree:?}");
    text.split("closure: ClosureId(")
        .skip(1)
        .map(|rest| rest[..rest.find(')').expect("id")].parse().expect("id"))
        .collect()
}

const SITES: &str = "define class <shape> (<object>)\nend;\n\
        define generic area(x);\n\
        define method area(s :: <shape>) => <integer>\n  1\nend;\n\
        define function first(s :: <shape>, n :: <integer>) => <integer>\n  \
        let a = area(s) + n;\n  \
        let f :: <callable> = method () => <integer>\n    area(as(<shape>, s)) + 1\n  end;\n  \
        a - area(s)\nend;\n";

fn function<'a>(module: &'a Module, name: &str) -> &'a Function {
    module
        .functions
        .iter()
        .find(|function| function.name == name)
        .expect("function")
}

/// Each annotation position, with `{C}` for the class it names, and
/// whether it names the class itself, as an abstract class may be named,
/// rather than the type of a value.
const ANNOTATION_POSITIONS: &[(&str, &str, bool)] = &[
    (
        "parameter",
        "define function f(x :: {C}) => <integer>\n  0\nend;\n",
        false,
    ),
    (
        "result",
        "define function f(x :: <object>) => {C}\n  as({C}, x)\nend;\n",
        false,
    ),
    (
        "let",
        "define function f(x :: <object>) => <integer>\n  \
             let y :: {C} = as({C}, x);\n  0\nend;\n",
        false,
    ),
    (
        "slot",
        "define class <holder> (<object>)\n  slot s :: {C};\nend;\n",
        false,
    ),
    ("generic", "define generic f(x :: {C}) => {C};\n", false),
    (
        "as",
        "define function f(x :: <object>) => <object>\n  as({C}, x)\nend;\n",
        false,
    ),
    (
        "instance?",
        "define function f(x :: <object>) => <boolean>\n  instance?(x, {C})\nend;\n",
        true,
    ),
    (
        "specializer",
        "define generic f(x) => <object>;\n\
             define method f(x :: {C}) => <object>\n  x\nend;\n",
        true,
    ),
    (
        "class parameter",
        "define function f(x :: class {C}) => <integer>\n  0\nend;\n",
        true,
    ),
    (
        "class slot",
        "define class <holder> (<object>)\n  slot s :: class {C};\nend;\n",
        true,
    ),
];

#[test]
fn every_kernel_class_resolves_in_every_annotation_position() {
    // Every kernel class, built-in or condition, is a type a program can
    // name wherever it names one, except that the abstract numeric
    // classes type no value yet.
    let builtins = BuiltinValueClass::ALL
        .iter()
        .map(|(kind, name)| (*name, kind.is_abstract() && kind.is_numeric()));
    let conditions = ConditionClass::ALL
        .iter()
        .map(|condition| (condition.name(), false));
    let mut failures = Vec::new();
    for (class, abstract_numeric) in builtins.chain(conditions) {
        for (position, template, names_class) in ANNOTATION_POSITIONS {
            if abstract_numeric && !names_class {
                continue;
            }
            let source = format!(
                "{}define function main() => <integer>\n  0\nend;\n",
                template.replace("{C}", class)
            );
            let module = lower_source(&source);
            if !module.diagnostics.is_empty() {
                failures.push(format!("{class} as {position}: {:?}", module.diagnostics));
                continue;
            }
            // A slot type resolves before the kernel classes exist, so
            // check it found the class it names, not merely a class.
            let Some(holder) = module.classes.iter().find(|item| item.name == "<holder>") else {
                continue;
            };
            let found = match holder.direct_slots[0].kind {
                ValueKind::ClassObject(class) => Some(class),
                kind => module.value_kind_class(kind),
            };
            let found = found.and_then(|id| module.classes.get(id.0 as usize));
            if found.is_none_or(|found| found.name != class) {
                failures.push(format!(
                    "{class} as {position} resolved to {:?}",
                    found.map(|found| &found.name)
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn check_sites_are_dense_per_owner_and_shared_with_closures() {
    let module = lower_source(&format!(
        "{SITES}define function second(s :: <shape>) => <integer>\n  area(s)\nend;"
    ));
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    let first = function(&module, "first");
    // `area(s)` and `+`, then the closure's cast, `area` and `+`, then
    // `area(s)` and `-`.
    assert_eq!(sites(&first.body), [0, 1, 5, 6]);
    let closures = closure_ids(&first.body);
    assert_eq!(closures.len(), 1);
    assert_eq!(sites(&module.closures[closures[0]].body), [2, 3, 4]);
    assert_eq!(sites(&function(&module, "second").body), [0]);
    assert!(sites(&module.methods[0].body).is_empty());
    let Expr::Binary { site, .. } = &first.body.result else {
        panic!("binary result");
    };
    assert_eq!(*site, Some(SiteId(6)));
    assert_eq!(SiteId(6).to_string(), "s6");
}

#[test]
fn indirect_entries_check_parameters_after_the_body_sites() {
    let module = lower_source(&format!(
        "{SITES}define function named(c :: class <shape>, s :: <shape>, n :: <integer>) => <integer>\n  area(s)\nend;\n\
             define function apply-named(c :: class <shape>) => <integer>\n  \
             let f :: <callable> = named;\n  \
             let g :: <callable> = method (k :: class <shape>, o :: <object>) => <integer> 1 end;\n  \
             0\nend;"
    ));
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    let shape = class_id(&module, "<shape>");
    // `first` is never a value, so only direct calls enter it.
    assert!(function(&module, "first").entry_checks.is_empty());
    assert!(function(&module, "apply-named").entry_checks.is_empty());
    // `named` is: its parameters are checked after `area(s)`, s0, the
    // `<integer>` too, since it arrives boxed.
    let named = function(&module, "named");
    assert_eq!(
        named.entry_checks,
        [
            EntryCheck {
                param: named.params[0],
                target: EntryTarget::ClassObject(shape),
                site: SiteId(1),
            },
            EntryCheck {
                param: named.params[1],
                target: EntryTarget::Instance(shape),
                site: SiteId(2),
            },
            EntryCheck {
                param: named.params[2],
                target: EntryTarget::Unbox(ValueKind::I64),
                site: SiteId(3),
            },
        ]
    );
    // A closure is only entered indirectly; its checks are sites of the
    // body creating it, and an `<object>` parameter needs none.
    let closures = closure_ids(&function(&module, "apply-named").body);
    let closure = &module.closures[closures[0]];
    assert_eq!(
        closure.entry_checks,
        [EntryCheck {
            param: closure.params[0],
            target: EntryTarget::ClassObject(shape),
            site: SiteId(0),
        }]
    );
}

#[test]
fn check_sites_survive_edits_to_other_definitions() {
    let numbering = |module: &Module| {
        let first = function(module, "first");
        let closures = closure_ids(&first.body)
            .into_iter()
            .map(|closure| sites(&module.closures[closure].body))
            .collect::<Vec<_>>();
        (sites(&first.body), closures)
    };
    let before = lower_source(&format!(
        "{SITES}define function second(s :: <shape>) => <integer>\n  area(s)\nend;"
    ));
    // A definition with checks and a closure is added before `first`,
    // and `second` gains checks.
    let after = lower_source(&format!(
        "define function zeroth(n :: <integer>) => <integer>\n  \
             let g :: <callable> = method () => <integer>\n    n * 2\n  end;\n  \
             -n\nend;\n\
             {SITES}define function second(s :: <shape>) => <integer>\n  \
             area(s) + area(s) * 3\nend;"
    ));
    assert!(after.diagnostics.is_empty(), "{:?}", after.diagnostics);
    assert_eq!(numbering(&before), numbering(&after));
    assert_eq!(sites(&function(&after, "zeroth").body), [1]);
    assert_eq!(sites(&function(&after, "second").body), [0, 1, 2, 3]);
}

#[test]
fn check_sites_are_numbered_after_result_inference() {
    // `helper` has an open result, so its callers are lowered again
    // once its result is inferred.
    let source = "define function helper(n :: <integer>)\n  n + 1\nend;\n\
             define function main() => <integer>\n  helper(2) + helper(3)\nend;";
    let module = lower_source(source);
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    assert_eq!(sites(&function(&module, "helper").body), [0]);
    assert_eq!(sites(&function(&module, "main").body), [0]);
    assert_eq!(module, lower_source(source));
    // Slot initializers and constants are numbered as their own roots.
    let module = lower_source(
        "define constant $k :: <integer> = 1 + 2 * 3;\n\
             define class <box> (<object>)\n  slot size :: <integer> = 4 - 5;\nend;\n\
             define function main() => <integer>\n  $k + make(<box>).size\nend;",
    );
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    assert_eq!(sites(&module.constants[0].value), [0, 1]);
    let class = module
        .classes
        .iter()
        .find(|class| class.name == "<box>")
        .expect("box");
    assert_eq!(sites(&class.direct_slots[0].init_value), [0]);
    assert_eq!(sites(&class.effective_slots[0].init_value), [0]);
    // The default copied into `make` is numbered with `main`.
    assert_eq!(sites(&function(&module, "main").body), [0, 1]);
}

#[test]
fn kind_type_maps_every_value_kind_to_its_values() {
    use interloko_model::types::{Atom, ClassHierarchy, IntRange, Metaobject, Type};

    let module = lower_source(
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  1\nend;",
    );
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    let class = |name: &str| {
        module
            .classes
            .iter()
            .find(|class| class.name == name)
            .map(|class| class.id)
            .expect("class")
    };
    let builtin = |kind| module.builtin_value_class(kind).expect("builtin class");
    let (shape, circle) = (class("<shape>"), class("<circle>"));
    let generic = GenericFunctionId(0);
    let method = module.methods[0].id;
    let slot = SlotId(0);
    let of = |atom| Type::of(atom, &module);

    let kinds = [
        ValueKind::Any,
        ValueKind::I64,
        ValueKind::F64,
        ValueKind::I32,
        ValueKind::U32,
        ValueKind::F32,
        ValueKind::Bool,
        ValueKind::Char,
        ValueKind::Position,
        ValueKind::String(builtin(BuiltinValueClass::String)),
        ValueKind::Symbol(builtin(BuiltinValueClass::Symbol)),
        ValueKind::Vector(builtin(BuiltinValueClass::Vector)),
        ValueKind::Object(shape),
        ValueKind::ClassObject(circle),
        ValueKind::GenericFunctionObject(generic),
        ValueKind::MethodObject(method),
        ValueKind::SlotDescriptorObject {
            class: circle,
            slot,
        },
        ValueKind::Callable,
        ValueKind::KnownCallable(KnownCallable::GenericFunction(generic)),
        ValueKind::Error,
        ValueKind::Union(UnionId(0)),
    ];
    for kind in kinds {
        // Exhaustive, so a new kind must be added to the list above.
        let expected = match kind {
            // A union this module does not have says nothing.
            ValueKind::Any | ValueKind::Error | ValueKind::Union(_) => Type::top(),
            ValueKind::I64 => of(Atom::Integer(IntRange::INTEGER)),
            ValueKind::I32 => of(Atom::Integer(IntRange::I32)),
            ValueKind::U32 => of(Atom::Integer(IntRange::U32)),
            ValueKind::F64 => of(Atom::Exact(builtin(BuiltinValueClass::DoubleFloat))),
            ValueKind::F32 => of(Atom::Exact(builtin(BuiltinValueClass::SingleFloat))),
            ValueKind::Bool => Type::union([Atom::Boolean(true), Atom::Boolean(false)], &module),
            ValueKind::Char => of(Atom::Exact(builtin(BuiltinValueClass::Character))),
            ValueKind::Position => of(Atom::Exact(builtin(BuiltinValueClass::StringPosition))),
            // Built-in value classes are closed, except `<vector>`,
            // which `<stretchy-vector>` extends.
            ValueKind::String(class) | ValueKind::Symbol(class) => of(Atom::Exact(class)),
            ValueKind::Vector(class) => of(Atom::Cone(class)),
            ValueKind::Object(class) => of(Atom::Cone(class)),
            ValueKind::ClassObject(_) => of(Atom::Exact(builtin(BuiltinValueClass::Class))),
            ValueKind::GenericFunctionObject(generic) => {
                of(Atom::Singleton(Metaobject::Generic(generic)))
            }
            ValueKind::MethodObject(method) => of(Atom::Singleton(Metaobject::Method(method))),
            ValueKind::SlotDescriptorObject { class, slot } => {
                of(Atom::Singleton(Metaobject::SlotDescriptor { class, slot }))
            }
            ValueKind::Callable | ValueKind::KnownCallable(_) => of(Atom::Callable),
        };
        let ty = module.kind_type(kind);
        assert_eq!(ty, expected, "{kind:?}");
        // Every class-shaped kind is bounded by its sem class.
        if let Some(class) = module.value_kind_class(kind) {
            assert_eq!(ty.class_bound(&module), Some(class), "{kind:?}");
        }
    }
    assert_eq!(
        module.kind_type(ValueKind::Object(OBJECT_CLASS_ID)),
        Type::top()
    );
    assert_eq!(
        module.kind_type(ValueKind::Object(builtin(BuiltinValueClass::Integer))),
        module.kind_type(ValueKind::I64)
    );
    assert!(module.is_closed(builtin(BuiltinValueClass::Integer)));
    assert!(!module.is_closed(builtin(BuiltinValueClass::Real)));
    assert!(!module.is_closed(circle));
    assert_eq!(module.superclass(circle), Some(shape));
    assert_eq!(
        format!(
            "{}",
            module
                .kind_type(ValueKind::SlotDescriptorObject {
                    class: circle,
                    slot
                })
                .display(&module)
        ),
        "singleton(<circle>.radius)"
    );
    assert_eq!(
        format!(
            "{}",
            module
                .kind_type(ValueKind::MethodObject(method))
                .display(&module)
        ),
        "singleton(area(<circle>))"
    );
}

#[test]
fn module_reports_recorded_expression_kinds() {
    let module = lower_source(
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define function widen() => <shape>\n  as(<shape>, make(<circle>))\nend;\n\
             define function main()\n  if (1 < 2) 3 else 4 end\nend;",
    );
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    let shape = module
        .classes
        .iter()
        .find(|class| class.name == "<shape>")
        .map(|class| class.id)
        .expect("shape class");
    let integer = module
        .builtin_value_class(BuiltinValueClass::Integer)
        .expect("integer class");

    assert_eq!(
        module.expr_kind(&module.functions[0].body.result),
        ValueKind::Object(shape)
    );
    assert_eq!(
        module.expr_kind(&module.functions[1].body.result),
        ValueKind::I64
    );
    assert_eq!(module.value_kind_class(ValueKind::I64), Some(integer));
    assert_eq!(module.builtin_value_kind(integer), Some(ValueKind::I64));
    assert_eq!(module.value_kind_class(ValueKind::Any), None);
    assert_eq!(module.builtin_value_kind(shape), None);
    let double_float = module
        .builtin_value_class(BuiltinValueClass::DoubleFloat)
        .expect("double-float class");
    assert_eq!(module.value_kind_class(ValueKind::F64), Some(double_float));
    assert_eq!(
        module.builtin_value_kind(double_float),
        Some(ValueKind::F64)
    );
}

fn lower_source_with_host_registry(source: &str, registry: &HostMetaRegistry) -> Module {
    let tree = grammar_frontend::parse_file(SourceFileId::ANONYMOUS, source).syntax;
    let ast = ast::lower(&tree);
    lower_with_host_registry(&ast, registry)
}

fn rust_circle_registry() -> HostMetaRegistry {
    let mut registry = HostMetaRegistry::new();
    registry.add_class(HostClass::new("<rust-circle>").with_slot(HostSlot::new(
        "radius",
        ValueKind::I64,
        "<integer>",
    )));
    registry
}

fn has_diagnostic(module: &Module, code: DiagnosticCode, args: &[(&str, &str)]) -> bool {
    module.diagnostics.iter().any(|diagnostic| {
        diagnostic.code == code
            && args.iter().all(|(name, value)| {
                diagnostic
                    .args
                    .iter()
                    .any(|arg| arg.name == *name && arg.value.render() == *value)
            })
    })
}

#[test]
fn duplicate_generic_and_method_parameters_identify_the_local() {
    for source in [
        "define generic g(s, #key k, k);",
        "define generic g(s, #key k);\ndefine method g(s :: <integer>, #key k, k) s end;",
        "define generic g(a, b);\ndefine method g(k :: <integer>, k :: <integer>) k end;",
    ] {
        let module = lower_source(source);
        assert!(
            has_diagnostic(&module, DiagnosticCode::DuplicateLocal, &[("local", "k")]),
            "{source}: {:?}",
            module.diagnostics
        );
    }
}

fn class_id(module: &Module, name: &str) -> ClassId {
    class(module, name).id
}

fn class<'a>(module: &'a Module, name: &str) -> &'a Class {
    module
        .classes
        .iter()
        .find(|class| class.name == name)
        .unwrap_or_else(|| panic!("missing class {name}"))
}

#[test]
fn object_is_a_real_root_class() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic score(x :: <object>) => <integer>;\n\
             define method score(x :: <object>)\n  1\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.classes[0].name, "<object>");
    assert_eq!(module.classes[0].superclass, None);
    assert_eq!(module.classes[1].name, "<circle>");
    assert_eq!(module.classes[1].superclass, Some(ClassId(0)));
    assert_eq!(module.methods[0].specializers, [Some(ClassId(0))]);
}

#[test]
fn resolves_locals_and_direct_calls() {
    let module = lower_source(
        "define function add(a, b)\n  a + b\nend;\n\
             define function main()\n  let x = 40;\n  add(x, 2)\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.functions.len(), 2);
    assert_eq!(module.functions[0].params, [LocalId(0), LocalId(1)]);
    assert_eq!(
        module.functions[1].body.lets().next().expect("a let").local,
        LocalId(0)
    );
    let Expr::DirectCall { function, args, .. } = &module.functions[1].body.result else {
        panic!("expected direct call");
    };
    assert_eq!(*function, FunctionId(0));
    assert_eq!(args.len(), 2);
}

#[test]
fn resolves_top_level_constants_and_reports_bad_initializers() {
    let module = lower_source(
        "define constant $answer :: <integer> = 40 + 2;\n\
             define constant $alias :: <integer> = $answer;\n\
             define function main()\n  $alias\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.constants.len(), 2);
    assert_eq!(module.constants[0].name, "$answer");
    assert_eq!(module.constants[0].result_kind, ValueKind::I64);
    assert!(matches!(
        module.functions[0].body.result,
        Expr::ConstantRef {
            constant: ConstantId(1),
            result_kind: ValueKind::I64,
            ..
        }
    ));

    let duplicate = lower_source(
        "define constant $answer = 1;\n\
             define constant $answer = 2;\n\
             define function main()\n  $answer\nend;",
    );
    assert!(has_diagnostic(
        &duplicate,
        DiagnosticCode::DuplicateDefinition,
        &[("kind", "constant"), ("name", "$answer")]
    ));

    let unresolved = lower_source("define function main()\n  $missing\nend;");
    assert!(has_diagnostic(
        &unresolved,
        DiagnosticCode::UnresolvedLocal,
        &[("local", "$missing")]
    ));

    let invalid = lower_source(
        "define function helper()\n  1\nend;\n\
             define constant $helper = helper;\n\
             define function main()\n  0\nend;",
    );
    assert!(has_diagnostic(
        &invalid,
        DiagnosticCode::ConstantInitializerTypeMismatch,
        &[("constant", "$helper")]
    ));

    let mismatch = lower_source(
        "define constant $answer :: <boolean> = 42;\n\
             define function main()\n  0\nend;",
    );
    assert!(has_diagnostic(
        &mismatch,
        DiagnosticCode::ConstantTypeMismatch,
        &[
            ("constant", "$answer"),
            ("expected", "<boolean>"),
            ("actual", "<integer>")
        ]
    ));
}

#[test]
fn a_string_loop_assigns_its_position_where_it_steps() {
    // The step advances the hidden position in place, so analyses that
    // ask what a loop assigns, such as typing's loop-head widening, see
    // it as assigned.
    let module = lower_source(
        "define function count(s :: <string>) => <integer>\n  \
             let n = 0;\n  for (c in s) n := n + 1 end;\n  n\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let function = &module.functions[0];
    let position = function
        .locals
        .iter()
        .find(|local| local.name == "c#for-position")
        .expect("the loop's position local")
        .id;
    assert!(
        function.body.assigned_locals().contains(&position),
        "{:?}",
        function.body.assigned_locals()
    );
}

#[test]
fn checks_local_type_annotations() {
    let module =
        lower_source("define function main()\n  let answer :: <integer> = 42;\n  answer\nend;");
    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.functions[0].locals[0].kind, ValueKind::I64);

    let mismatch =
        lower_source("define function main()\n  let answer :: <boolean> = 42;\n  answer\nend;");
    assert!(has_diagnostic(
        &mismatch,
        DiagnosticCode::LocalTypeMismatch,
        &[
            ("local", "answer"),
            ("expected", "<boolean>"),
            ("actual", "<integer>")
        ]
    ));
}

#[test]
fn resolves_known_callable_values_and_their_calls() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
             define function inc(x :: <integer>)\n  x + 1\nend;\n\
             define function main()\n  let f = inc;\n  let g = area;\n  (f)(2) + (g)(make(<circle>, radius: 3))\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(
        module.functions[1].locals[0].kind,
        ValueKind::KnownCallable(KnownCallable::DirectFunction(FunctionId(0)))
    );
    assert_eq!(
        module.functions[1].locals[1].kind,
        ValueKind::KnownCallable(KnownCallable::GenericFunction(GenericFunctionId(0)))
    );
    let Expr::Binary { lhs, rhs, .. } = &module.functions[1].body.result else {
        panic!("expected binary result");
    };
    let Expr::CallableCall { callable, .. } = lhs.as_ref() else {
        panic!("expected direct apply to remain a callable call");
    };
    assert!(matches!(
        callable.as_ref(),
        Expr::Local {
            local: LocalId(0),
            result_kind: ValueKind::KnownCallable(KnownCallable::DirectFunction(FunctionId(0))),
            ..
        }
    ));
    let Expr::CallableCall { callable, .. } = rhs.as_ref() else {
        panic!("expected generic apply to remain a callable call");
    };
    assert!(matches!(
        callable.as_ref(),
        Expr::Local {
            local: LocalId(1),
            result_kind: ValueKind::KnownCallable(KnownCallable::GenericFunction(
                GenericFunctionId(0)
            )),
            ..
        }
    ));
}

#[test]
fn limited_types_written_as_values_are_type_objects() {
    let module = lower_source(
        "define function main() => <boolean>\n  \
             let t = limited(<integer>, min: 0, max: 9);\n  \
             let member = instance?(3, t);\n  \
             t = <u32>\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let limited_integer = class_id(&module, "<limited-integer>");
    let body = &module.functions[0].body;
    assert_eq!(
        body.lets().next().expect("a let").value,
        Expr::TypeObject {
            object: TypeObject::limited(IntRange {
                min: Some(0),
                max: Some(9)
            }),
            class: limited_integer,
            span: body.lets().next().expect("a let").value.span(),
        }
    );
    assert_eq!(
        module.functions[0].locals[0].kind,
        ValueKind::Object(limited_integer)
    );
    assert!(matches!(
        body.lets().nth(1).expect("a let").value,
        Expr::IntrinsicCall {
            intrinsic: Intrinsic::InstanceOfType,
            result_kind: ValueKind::Bool,
            ..
        }
    ));
    let Expr::ValueEqual { rhs, .. } = &body.result else {
        panic!("expected type objects compared, got {:?}", body.result);
    };
    assert!(matches!(
        rhs.as_ref(),
        Expr::TypeObject {
            object: TypeObject::LimitedInteger {
                named: Some(LimitedInteger::U32),
                ..
            },
            ..
        }
    ));
}

#[test]
fn resolves_generic_callable_metaobject_intrinsic_args() {
    let module = lower_source(
        "define generic area(x);\n\
             define function main() => <string>\n  generic-function-name(area)\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let Expr::IntrinsicCall {
        intrinsic, args, ..
    } = &module.functions[0].body.result
    else {
        panic!("expected intrinsic call");
    };
    assert_eq!(*intrinsic, Intrinsic::GenericFunctionName);
    assert!(matches!(
        args.as_slice(),
        [Expr::GenericFunctionObject {
            generic: GenericFunctionId(0),
            ..
        }]
    ));
}

#[test]
fn slot_getters_are_generics_whose_methods_read_the_slots() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <wheel> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  let getter = radius;\n  (getter)(make(<circle>, radius: 3))\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let getter = module
        .generics
        .iter()
        .find(|generic| generic.name == "radius")
        .expect("the getter is a generic");
    assert_eq!(
        getter.origin,
        GenericFunctionOrigin::SlotGetter { generic: getter.id }
    );
    assert_eq!(getter.result_kinds, [ValueKind::I64]);
    let readers = module
        .methods
        .iter()
        .filter(|method| method.generic == getter.id)
        .map(|method| method.specializers.clone())
        .collect::<Vec<_>>();
    let (circle, wheel) = (class_id(&module, "<circle>"), class_id(&module, "<wheel>"));
    assert_eq!(readers, [vec![Some(circle)], vec![Some(wheel)]]);
    assert_eq!(
        module.functions[0].locals[0].kind,
        ValueKind::KnownCallable(KnownCallable::GenericFunction(getter.id))
    );
    // Sealed over the slots' classes: a method for one would override a
    // getter, while one for another class may join.
    assert_eq!(
        module.slot_getter_overridden(getter.id, &[Some(circle)]),
        Some(circle)
    );
    assert_eq!(
        module.slot_getter_overridden(getter.id, &[Some(OBJECT_CLASS_ID)]),
        None
    );
}

#[test]
fn slot_reads_of_a_known_class_skip_the_getter_generic() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <wheel> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function known(c :: <circle>) => <integer>\n  c.radius + radius(c)\nend;\n\
             define function any(o :: <object>) => <integer>\n  o.radius\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let Expr::Binary { lhs, rhs, .. } = &module.functions[0].body.result else {
        panic!("expected the sum of two reads");
    };
    assert!(matches!(lhs.as_ref(), Expr::AccessorCall { .. }));
    assert!(matches!(rhs.as_ref(), Expr::AccessorCall { .. }));
    assert!(matches!(
        &module.functions[1].body.result,
        Expr::GenericCall { generic, .. } if module.generics[generic.0 as usize].name == "radius"
    ));
}

#[test]
fn resolves_runtime_callable_parameters() {
    let module = lower_source(
        "define function inc(x)\n  x + 1\nend;\n\
             define function callit(f :: <callable>) => <integer>\n  f(41)\nend;\n\
             define function main()\n  callit(inc)\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.functions[1].param_kinds, [ValueKind::Callable]);
    let Expr::CallableCall {
        callable,
        arg_kinds,
        result_kinds,
        ..
    } = &module.functions[1].body.result
    else {
        panic!("expected runtime callable apply");
    };
    assert_eq!(arg_kinds, &[ValueKind::I64]);
    assert_eq!(result_kinds, &[ValueKind::I64]);
    assert!(matches!(
        callable.as_ref(),
        Expr::Local {
            local: LocalId(0),
            result_kind: ValueKind::Callable,
            ..
        }
    ));
}

#[test]
fn a_rest_call_makes_its_vector_and_apply_spreads_its_last_argument() {
    let module = lower_source(
        "define function count(a, #rest xs) => <integer>\n  size(xs)\nend;\n\
             define function direct() => <integer>\n  count(1, 2, 3)\nend;\n\
             define function spread() => <integer>\n  apply(count, 1, #[2, 3])\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    assert!(module.functions[0].rest);
    let Expr::DirectCall { args, .. } = &module.functions[1].body.result else {
        panic!("expected a direct call");
    };
    assert_eq!(args.len(), 2);
    assert!(matches!(&args[1], Expr::VectorLiteral { elements, .. } if elements.len() == 2));
    // `apply` collects its arguments into one vector, then calls through
    // the function's value with it.
    let mut spread = false;
    visit_evaluated(&module.functions[2].body.result, &mut |expr| {
        spread |= matches!(
            expr,
            Expr::CallableCall {
                arguments: CallArguments::Spread,
                args,
                ..
            } if args.len() == 1
        );
    });
    assert!(spread);
}

#[test]
fn reports_invalid_apply_targets() {
    let non_callable = lower_source("define function main()\n  apply(1, #[2])\nend;");
    assert!(has_diagnostic(
        &non_callable,
        DiagnosticCode::ApplyTargetTypeMismatch,
        &[("actual", "<integer>")]
    ));
    // With nothing narrower expected, an untyped call keeps one
    // `<object>`.
    let untyped =
        lower_source("define function run(f :: <callable>)\n  let r = apply(f, #[4]);\n  r\nend;");
    assert_eq!(untyped.diagnostics, Vec::new());
    assert_eq!(untyped.functions[0].result_kinds, [ValueKind::Any]);
}

#[test]
fn an_unresolved_class_does_not_cascade() {
    let source = "define generic evaluate(x, env);\n\
             define method evaluate(x :: <lisp-pair>, env :: <object>) 1 end;\n\
             define method evaluate(x :: <lisp-symbol>, env :: <object>) 2 end;\n\
             define function main() => <integer>\n\
               let p :: <lisp-pair> = 3;\n  p.size + evaluate(1, 2)\nend;";
    let module = lower_source(source);
    let codes = module
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect::<Vec<_>>();
    assert_eq!(codes, vec![DiagnosticCode::UnresolvedClass; 3]);
    // Each names its specializer's own span, not the parameter's.
    let start = source.find("<lisp-pair>").unwrap_or(0);
    assert!(module.diagnostics.iter().any(|diagnostic| {
        (diagnostic.span.start, diagnostic.span.end) == (start, start + "<lisp-pair>".len())
    }));
}

#[test]
fn resolves_host_backed_classes_and_methods() {
    let registry = rust_circle_registry();
    let module = lower_source_with_host_registry(
        "define generic area(x :: <object>) => <integer>;\n\
             define method area(c :: <rust-circle>) => <integer>\n  c.radius * c.radius\nend;\n\
             define function radius(c :: <rust-circle>) => <integer>\n  c.radius\nend;",
        &registry,
    );

    assert_eq!(module.diagnostics, Vec::new());
    let rust_circle = class(&module, "<rust-circle>");
    assert_eq!(
        rust_circle.origin,
        ClassOrigin::HostBacked {
            host_class: HostClassId(0),
        }
    );
    assert_eq!(
        rust_circle.direct_slots[0].origin,
        SlotOrigin::HostBacked {
            host_class: HostClassId(0),
            host_slot: HostSlotId(0),
        }
    );
    assert_eq!(module.methods[0].specializer, rust_circle.id);
    assert!(matches!(module.methods[0].body.result, Expr::Binary { .. }));
}

#[test]
fn rejects_make_for_host_backed_classes() {
    let registry = rust_circle_registry();
    let module = lower_source_with_host_registry(
        "define function main()\n  make(<rust-circle>, radius: 10)\nend;",
        &registry,
    );

    assert!(has_diagnostic(
        &module,
        DiagnosticCode::HostBackedMake,
        &[("class", "<rust-circle>")]
    ));
}

#[test]
fn resolves_classes_methods_slots_and_generic_calls() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x);\n\
             define method area(c :: <circle>)\n  c.radius * c.radius\nend;\n\
             define function main()\n  area(make(<circle>, radius: 10))\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let circle = class(&module, "<circle>");
    assert_eq!(circle.direct_slots[0].id, SlotId(0));
    assert_eq!(circle.direct_slots[0].kind, ValueKind::I64);
    assert_eq!(
        circle.direct_slots[0].accessor.definition,
        circle.direct_slots[0].definition
    );
    assert_eq!(module.generics[0].id, GenericFunctionId(0));
    assert_eq!(module.methods[0].id, MethodId(0));
    assert_eq!(module.methods[0].generic, GenericFunctionId(0));
    assert_eq!(module.methods[0].specializer, circle.id);
    let Expr::GenericCall { generic, args, .. } = &module.functions[0].body.result else {
        panic!("expected generic call");
    };
    assert_eq!(*generic, GenericFunctionId(0));
    assert!(matches!(
        args[0],
        Expr::MakeObject {
            class_id,
            ..
        } if class_id == circle.id
    ));
    let Expr::Binary { lhs, .. } = &module.methods[0].body.result else {
        panic!("expected method body binary expression");
    };
    assert!(matches!(
        lhs.as_ref(),
        Expr::AccessorCall {
            class,
            slot: SlotId(0),
            ..
        } if *class == circle.id
    ));
}

#[test]
fn finalizes_inherited_slots_before_direct_slots() {
    let module = lower_source(
        "define class <shape> (<object>)\n  slot x :: <integer>, required-init-keyword: x:;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, required-init-keyword: y:;\nend;\n\
             define function main()\n  make(<point>, x: 2, y: 3).x\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let shape_id = class_id(&module, "<shape>");
    let point = class(&module, "<point>");
    assert_eq!(point.superclass, Some(shape_id));
    assert!(point.finalized);
    assert_eq!(point.direct_slots.len(), 1);
    assert_eq!(point.effective_slots.len(), 2);
    assert_eq!(point.effective_slots[0].name, "x");
    assert_eq!(point.effective_slots[0].source_class, shape_id);
    assert_eq!(point.effective_slots[0].source_slot, SlotId(0));
    assert_eq!(point.effective_slots[1].name, "y");
    assert_eq!(point.effective_slots[1].source_class, point.id);
    let plan = &point.initialization_plan;
    assert_eq!(plan.class, point.id);
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].slot, SlotId(0));
    assert_eq!(plan.steps[0].init_keyword, "x");
    assert!(plan.steps[0].inherited);
    assert!(plan.steps[0].required_init_keyword);
    assert_eq!(plan.steps[1].slot, SlotId(1));
    assert_eq!(plan.steps[1].init_keyword, "y");
    assert!(!plan.steps[1].inherited);
    assert!(plan.steps[1].required_init_keyword);

    let Expr::AccessorCall { class, slot, .. } = &module.functions[0].body.result else {
        panic!("expected inherited slot read");
    };
    assert_eq!(*class, point.id);
    assert_eq!(*slot, SlotId(0));
}

#[test]
fn defines_the_kernel_condition_classes_in_every_module() {
    let module = lower_source(
        "define class <bad-input> (<error>)\n  slot cause :: <type-error>;\nend;\n\
             define function main()\n  make(<type-error>, value: 1, expected-type: <string>, \
             site: \"here\", code: \"type-error.cast\").type-error-site\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let condition = class_id(&module, "<condition>");
    let error = class_id(&module, "<error>");
    let type_error = class(&module, "<type-error>");
    assert_eq!(class(&module, "<error>").superclass, Some(condition));
    assert_eq!(type_error.superclass, Some(error));
    assert_eq!(
        type_error.origin,
        ClassOrigin::Condition {
            class: ConditionClass::TypeError
        }
    );
    let names = type_error
        .effective_slots
        .iter()
        .map(|slot| slot.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "type-error-value",
            "type-error-expected-type",
            "type-error-site",
            "type-error-code"
        ]
    );
    assert!(
        type_error
            .direct_slots
            .iter()
            .all(|slot| slot.mutability == SlotMutability::Constant)
    );
    // A source slot names a kernel class before the kernel classes are
    // added after the built-in value classes.
    let bad_input = class(&module, "<bad-input>");
    assert_eq!(bad_input.superclass, Some(error));
    assert_eq!(
        bad_input.direct_slots[0].kind,
        ValueKind::Object(type_error.id)
    );
    assert!(
        module
            .generics
            .iter()
            .all(|generic| !generic.name.starts_with("type-error-"))
    );
    // Kernel classes are appended, so no other class id moves.
    let no_method = class(&module, "<no-applicable-method>");
    assert_eq!(no_method.superclass, Some(error));
    assert_eq!(no_method.id.0, type_error.id.0 + 1);
    let select_error = class(&module, "<select-error>");
    assert_eq!(select_error.superclass, Some(error));
    assert_eq!(select_error.id.0, no_method.id.0 + 1);
    let not_found = class(&module, "<not-found-error>");
    assert_eq!(not_found.superclass, Some(error));
    assert_eq!(not_found.id.0, select_error.id.0 + 1);
    let immutable = class(&module, "<immutable-collection-error>");
    assert_eq!(immutable.superclass, Some(error));
    assert_eq!(immutable.id.0, not_found.id.0 + 1);
    let modified = class(&module, "<collection-modified-error>");
    assert_eq!(modified.superclass, Some(error));
    assert_eq!(modified.id.0, immutable.id.0 + 1);
    assert_eq!(
        not_found
            .effective_slots
            .iter()
            .map(|slot| slot.name.as_str())
            .collect::<Vec<_>>(),
        [
            "not-found-error-collection",
            "not-found-error-key",
            "not-found-error-code"
        ]
    );
    assert_eq!(
        select_error
            .effective_slots
            .iter()
            .map(|slot| (slot.name.as_str(), slot.kind))
            .collect::<Vec<_>>(),
        [("select-error-value", ValueKind::Any)]
    );
    let cycle = class(&module, "<constant-cycle-error>");
    assert_eq!(cycle.superclass, Some(error));
    assert_eq!(cycle.id.0, modified.id.0 + 1);
    let by_zero = class(&module, "<division-by-zero-error>");
    assert_eq!(by_zero.superclass, Some(error));
    assert_eq!(by_zero.id.0, cycle.id.0 + 1);
    let unknown_keyword = class(&module, "<unknown-keyword-error>");
    assert_eq!(unknown_keyword.superclass, Some(error));
    assert_eq!(unknown_keyword.id.0, by_zero.id.0 + 1);
    let simple = class(&module, "<simple-error>");
    assert_eq!(simple.superclass, Some(error));
    assert_eq!(simple.id.0, unknown_keyword.id.0 + 1);
    assert_eq!(
        simple
            .effective_slots
            .iter()
            .map(|slot| slot.name.as_str())
            .collect::<Vec<_>>(),
        ["condition-format-string", "condition-format-arguments"]
    );
    let argument_count = class(&module, "<argument-count-error>");
    assert_eq!(argument_count.superclass, Some(error));
    assert_eq!(argument_count.id.0, simple.id.0 + 1);
    let stack_overflow = class(&module, "<stack-overflow-error>");
    assert_eq!(stack_overflow.superclass, Some(error));
    assert_eq!(stack_overflow.id.0, argument_count.id.0 + 1);
    assert_eq!(stack_overflow.id.0 as usize, module.classes.len() - 1);
    assert!(stack_overflow.effective_slots.is_empty());
    assert_eq!(
        argument_count
            .effective_slots
            .iter()
            .map(|slot| (slot.name.as_str(), slot.kind))
            .collect::<Vec<_>>(),
        [
            ("argument-count-error-expected", ValueKind::I64),
            ("argument-count-error-actual", ValueKind::I64)
        ]
    );
    assert_eq!(
        unknown_keyword
            .effective_slots
            .iter()
            .map(|slot| (slot.name.as_str(), slot.kind))
            .collect::<Vec<_>>(),
        [(
            "unknown-keyword-error-keyword",
            ValueKind::Symbol(class_id(&module, "<symbol>"))
        )]
    );
    assert_eq!(
        by_zero
            .effective_slots
            .iter()
            .map(|slot| (slot.name.as_str(), slot.kind))
            .collect::<Vec<_>>(),
        [("division-by-zero-error-dividend", ValueKind::I64)]
    );
    let string = ValueKind::String(class_id(&module, "<string>"));
    assert_eq!(
        cycle
            .effective_slots
            .iter()
            .map(|slot| (slot.name.as_str(), slot.kind))
            .collect::<Vec<_>>(),
        [
            ("constant-cycle-error-constant", string),
            ("constant-cycle-error-reader", string),
            ("constant-cycle-error-code", string),
        ]
    );
    let kinds = no_method
        .effective_slots
        .iter()
        .map(|slot| (slot.name.as_str(), slot.kind))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            (
                "no-applicable-method-generic",
                ValueKind::Object(class_id(&module, "<generic-function>"))
            ),
            (
                "no-applicable-method-arguments",
                ValueKind::Vector(class_id(&module, "<vector>"))
            ),
            (
                "no-applicable-method-code",
                ValueKind::String(class_id(&module, "<string>"))
            ),
        ]
    );
}

#[test]
fn treats_single_inheritance_as_nominal_subtyping() {
    let module = lower_source(
        "define class <shape> (<object>)\n  slot size :: <integer>, init-value: 5;\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 7;\nend;\n\
             define class <holder> (<object>)\n  slot item :: <shape>;\nend;\n\
             define function hold(s :: <shape>) => <shape>\n  s\nend;\n\
             define function build() => <shape>\n  make(<circle>)\nend;\n\
             define generic describe(x :: <shape>) => <integer>;\n\
             define method describe(c :: <circle>) => <integer>\n  c.radius\nend;\n\
             define function main()\n  hold(make(<circle>)).size + build().size + make(<holder>, item: make(<circle>)).item.size + describe(make(<circle>))\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let shape_id = class_id(&module, "<shape>");
    let circle_id = class_id(&module, "<circle>");
    let holder = class(&module, "<holder>");
    assert_eq!(holder.direct_slots[0].kind, ValueKind::Object(shape_id));
    assert_eq!(
        module.functions[0].result_kinds,
        [ValueKind::Object(shape_id)]
    );
    assert_eq!(
        module.functions[1].result_kinds,
        [ValueKind::Object(shape_id)]
    );
    assert_eq!(module.methods[0].specializer, circle_id);
}

#[test]
fn resolves_parent_instance_tests_casts_and_restart_conditions() {
    let module = lower_source(
        "define class <problem> (<object>)\n  slot fallback :: <integer>, init-value: 1;\nend;\n\
             define class <invalid-radius> (<problem>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  handle if (instance?(make(<invalid-radius>), <problem>)) as(<problem>, make(<invalid-radius>)).fallback else 0 end with restart e :: <problem> e.fallback end\nend;\n\
             define function recover()\n  handle signal(make(<invalid-radius>)) with restart e :: <problem> e.fallback end\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let problem_id = class_id(&module, "<problem>");
    let invalid_radius_id = class_id(&module, "<invalid-radius>");
    let Expr::Handle { body, .. } = &module.functions[0].body.result else {
        panic!("expected handle");
    };
    let Expr::If {
        condition,
        then_branch,
        ..
    } = body.as_ref()
    else {
        panic!("expected if");
    };
    assert!(matches!(
        condition.as_ref(),
        Expr::InstanceOf {
            class,
            ..
        } if *class == problem_id
    ));
    let Expr::AccessorCall {
        receiver, class, ..
    } = then_branch.as_ref()
    else {
        panic!("expected parent slot read");
    };
    assert_eq!(*class, problem_id);
    assert!(matches!(
        receiver.as_ref(),
        Expr::Cast {
            class,
            ..
        } if *class == problem_id
    ));

    let Expr::Handle { body, restart, .. } = &module.functions[1].body.result else {
        panic!("expected restart handle");
    };
    assert_eq!(restart.specializer, problem_id);
    assert!(matches!(
        body.as_ref(),
        Expr::Signal {
            condition_class,
            ..
        } if *condition_class == invalid_radius_id
    ));
}

#[test]
fn keeps_sibling_instance_tests_and_casts_impossible() {
    let instance = lower_source(
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\nend;\n\
             define class <square> (<shape>)\nend;\n\
             define function main()\n  instance?(make(<square>), <circle>)\nend;",
    );
    assert!(has_diagnostic(
        &instance,
        DiagnosticCode::InstanceOfImpossible,
        &[("actual", "<square>"), ("expected", "<circle>")]
    ));

    let cast = lower_source(
        "define class <shape> (<object>)\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 1;\nend;\n\
             define class <square> (<shape>)\nend;\n\
             define function main()\n  as(<circle>, make(<square>)).radius\nend;",
    );
    assert!(has_diagnostic(
        &cast,
        DiagnosticCode::CastImpossible,
        &[("actual", "<square>"), ("expected", "<circle>")]
    ));
}

#[test]
fn reports_bad_superclasses_and_effective_slot_conflicts() {
    let unknown = lower_source(
        "define class <child> (<missing>)\nend;\n\
             define function main()\n  0\nend;",
    );
    assert!(has_diagnostic(
        &unknown,
        DiagnosticCode::UnresolvedSuperclass,
        &[("superclass", "<missing>"), ("class", "<child>")]
    ));

    let primitive = lower_source(
        "define class <bad> (<boolean>)\nend;\n\
             define function main()\n  0\nend;",
    );
    assert!(has_diagnostic(
        &primitive,
        DiagnosticCode::InvalidPrimitiveSuperclass,
        &[("class", "<bad>"), ("superclass", "<boolean>")]
    ));

    let duplicate = lower_source(
        "define class <shape> (<object>)\n  slot radius :: <integer>, init-value: 1;\nend;\n\
             define class <circle> (<shape>)\n  slot radius :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  0\nend;",
    );
    assert!(has_diagnostic(
        &duplicate,
        DiagnosticCode::DuplicateEffectiveSlot,
        &[("class", "<circle>"), ("slot", "radius")]
    ));
    assert!(has_diagnostic(
        &duplicate,
        DiagnosticCode::DuplicateEffectiveAccessor,
        &[("class", "<circle>"), ("accessor", "radius")]
    ));
}

#[test]
fn resolves_typed_generic_contracts_and_method_returns() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x :: <object>) => <integer>;\n\
             define method area(c :: <circle>) => <integer>\n  c.radius * c.radius\nend;\n\
             define function main()\n  area(make(<circle>, radius: 10))\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.generics[0].params, ["x"]);
    assert_eq!(module.generics[0].param_kinds, [Some(ValueKind::Any)]);
    assert_eq!(module.generics[0].result_kinds, [ValueKind::I64]);
    assert_eq!(
        module.generics[0].return_annotation,
        Some(vec![ValueKind::I64])
    );
    assert_eq!(
        module.methods[0].return_annotation,
        Some(vec![ValueKind::I64])
    );
    assert_eq!(module.methods[0].result_kinds, [ValueKind::I64]);
    let Expr::GenericCall { generic, .. } = &module.functions[0].body.result else {
        panic!("expected generic call");
    };
    assert_eq!(*generic, GenericFunctionId(0));
}

#[test]
fn limited_types_resolve_to_integers_with_ranges() {
    let module = lower_source(
        "define generic send(n :: limited(<integer>, min: 0));\n\
             define method send(n :: limited(<integer>, min: 0))\n  n\nend;\n\
             define function f(n :: limited(<integer>, min: -1, max: 255)) => limited(<integer>, max: 9)\n  \
             let m :: limited(<integer>) = n;\n  0\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let function = &module.functions[0];
    let byte = IntRange {
        min: Some(-1),
        max: Some(255),
    };
    assert_eq!(function.param_kinds, [ValueKind::I64]);
    assert_eq!(function.param_ranges, [Some(byte)]);
    assert_eq!(function.locals[0].range, Some(byte));
    // `limited(<integer>)` is every `<integer>`.
    assert_eq!(function.locals[1].range, None);
    assert_eq!(
        function.result_ranges,
        [Some(IntRange {
            min: None,
            max: Some(9)
        })]
    );
    let at_least_zero = IntRange {
        min: Some(0),
        max: None,
    };
    assert_eq!(module.generics[0].param_ranges, [Some(at_least_zero)]);
    assert_eq!(module.methods[0].locals[0].range, Some(at_least_zero));
    let contract = module.function_contract(function);
    let names = contract
        .params
        .iter()
        .chain(&contract.results)
        .map(|value| value.display(&module).to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "limited(<integer>, min: -1, max: 255)",
            "limited(<integer>, max: 9)"
        ]
    );
}

#[test]
fn reports_limited_types_that_name_no_range() {
    type Case<'a> = (&'a str, DiagnosticCode, &'a [(&'a str, &'a str)]);
    let cases: [Case<'_>; 6] = [
        (
            "limited(<string>, max: 1)",
            DiagnosticCode::LimitedTypeBase,
            &[("base", "<string>")],
        ),
        (
            "limited(<integer>, size: 1)",
            DiagnosticCode::LimitedTypeOption,
            &[("option", "size")],
        ),
        (
            "limited(<integer>, min: 1, min: 2)",
            DiagnosticCode::LimitedTypeOption,
            &[("option", "min")],
        ),
        (
            "limited(<integer>, max: 1.5)",
            DiagnosticCode::LimitedTypeBound,
            &[("option", "max"), ("bound", "1.5")],
        ),
        (
            "limited(<integer>, max: 99999999999999999999)",
            DiagnosticCode::LimitedTypeBound,
            &[("option", "max")],
        ),
        (
            "limited(<integer>, min: 5, max: 4)",
            DiagnosticCode::EmptyLimitedType,
            &[("type", "limited(<integer>, min: 5, max: 4)")],
        ),
    ];
    for (ty, code, args) in cases {
        let module = lower_source(&format!("define function f(n :: {ty})\n  0\nend;"));
        assert!(
            has_diagnostic(&module, code, args),
            "{ty}: {:?}",
            module.diagnostics
        );
    }
    // A method may accept more than its generic's range, but not less.
    let wider = lower_source(
        "define generic send(n :: limited(<integer>, min: 0, max: 9));\n\
             define method send(n :: limited(<integer>, min: -5))\n  n\nend;",
    );
    assert_eq!(wider.diagnostics, Vec::new());
    // Sends check the generic's range, which the body may assume.
    assert_eq!(
        wider.methods[0].locals[0].range,
        Some(IntRange {
            min: Some(0),
            max: Some(9)
        })
    );
    let module = lower_source(
        "define generic send(n :: limited(<integer>, min: 0));\n\
             define method send(n :: limited(<integer>, min: 1))\n  n\nend;",
    );
    assert!(has_diagnostic(
        &module,
        DiagnosticCode::LimitedTypeSpecializer,
        &[("type", "limited(<integer>, min: 1)")]
    ));
    // A callable signature compares ranges as a contract does.
    let module = lower_source(
        "define function digit(n :: limited(<integer>, min: 0, max: 9)) => <integer>\n  n\nend;\n\
             define function main() => <integer>\n  \
             let f :: callable(<integer>) => <integer> = digit;\n  0\nend;",
    );
    assert!(has_diagnostic(
        &module,
        DiagnosticCode::CallableParameterVariance,
        &[("accepted", "limited(<integer>, min: 0, max: 9)")]
    ));
}

#[test]
fn reports_typed_generic_contract_mismatches() {
    let bad_call = lower_source(
        "define generic area(x :: <object>) => <integer>;\n\
             define function main()\n  area(1)\nend;",
    );
    assert!(has_diagnostic(
        &bad_call,
        DiagnosticCode::GenericWithoutMethods,
        &[
            ("generic", "area"),
            ("argument_index", "1"),
            ("actual", "<integer>"),
            ("class", "<integer>")
        ]
    ));

    // Methods on object classes only: the diagnostic names them, and
    // the class a method would need to take the argument.
    let shapes = "define class <circle> (<object>)\nend;\n\
             define class <square> (<object>)\nend;\n\
             define generic area(x) => <integer>;\n\
             define method area(c :: <circle>) => <integer>\n  1\nend;\n\
             define method area(s :: <square>) => <integer>\n  2\nend;\n";
    for (call, actual, class) in [
        ("area(5)", "<integer>", "<integer>"),
        ("area(2.5)", "<double-float>", "<double-float>"),
        ("area(#t)", "<boolean>", "<boolean>"),
        ("area(area)", "generic `area`", "<function>"),
    ] {
        let module = lower_source(&format!("{shapes}define function main()\n  {call}\nend;"));
        assert!(
            has_diagnostic(
                &module,
                DiagnosticCode::NoApplicableMethod,
                &[
                    ("generic", "area"),
                    ("argument_index", "1"),
                    ("actual", actual),
                    ("specializers", "<circle>, <square>"),
                    ("class", class)
                ]
            ),
            "{call}: {:?}",
            module.diagnostics
        );
    }

    let bad_method_return = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x :: <object>) => <integer>;\n\
             define method area(c :: <circle>) => <boolean>\n  #t\nend;",
    );
    assert!(has_diagnostic(
        &bad_method_return,
        DiagnosticCode::GenericMethodResultTypeMismatch,
        &[
            ("method", "area"),
            ("actual", "<boolean>"),
            ("expected", "<integer>")
        ]
    ));

    let bad_body = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define generic area(x :: <object>) => <integer>;\n\
             define method area(c :: <circle>) => <integer>\n  #t\nend;",
    );
    assert!(has_diagnostic(
        &bad_body,
        DiagnosticCode::MethodReturnTypeMismatch,
        &[
            ("method", "area"),
            ("expected", "<integer>"),
            ("actual", "<boolean>")
        ]
    ));

    let bad_specializer = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
             define generic area(x :: <circle>) => <integer>;\n\
             define method area(s :: <square>) => <integer>\n  s.side * s.side\nend;",
    );
    assert!(has_diagnostic(
        &bad_specializer,
        DiagnosticCode::GenericMethodSpecializerTypeMismatch,
        &[
            ("method", "area"),
            ("actual", "<square>"),
            ("expected", "<circle>")
        ]
    ));
}

#[test]
fn resolves_explicit_slot_accessor_calls() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  let c = make(<circle>, radius: 7);\n  radius(c)\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle = class(&module, "<circle>");
    let Expr::AccessorCall {
        accessor,
        class,
        slot,
        result_kind,
        ..
    } = &module.functions[0].body.result
    else {
        panic!("expected accessor call");
    };
    assert_eq!(*accessor, circle.direct_slots[0].definition);
    assert_eq!(*class, circle.id);
    assert_eq!(*slot, SlotId(0));
    assert_eq!(*result_kind, ValueKind::I64);
}

#[test]
fn resolves_class_objects_for_make_and_class_of() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  let c = <circle>;\n  make(c, radius: 7).radius\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle_id = class_id(&module, "<circle>");
    assert_eq!(
        module.functions[0].locals[0].kind,
        ValueKind::ClassObject(circle_id)
    );
    let Expr::ClassObject { class, .. } =
        &module.functions[0].body.lets().next().expect("a let").value
    else {
        panic!("expected class object let value");
    };
    assert_eq!(*class, circle_id);

    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  let c = make(<circle>, radius: 7);\n  let k = class-of(c);\n  make(k, radius: 8).radius\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle_id = class_id(&module, "<circle>");
    assert_eq!(
        module.functions[0].locals[1].kind,
        ValueKind::ClassObject(circle_id)
    );
    let Expr::ClassOf { class, .. } = &module.functions[0].body.lets().nth(1).expect("a let").value
    else {
        panic!("expected class-of expression");
    };
    assert_eq!(*class, circle_id);
}

#[test]
fn resolves_typed_direct_function_signatures() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function keep?(flag :: <boolean>) => <boolean>\n  flag\nend;\n\
             define function build(klass :: class <circle>, radius :: <integer>) => <circle>\n  make(klass, radius: radius)\nend;\n\
             define function main()\n  if (keep?(#t)) build(<circle>, 4).radius else 0 end\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle_id = class_id(&module, "<circle>");
    assert_eq!(module.functions[0].param_kinds, [ValueKind::Bool]);
    assert_eq!(
        module.functions[0].return_annotation,
        Some(vec![ValueKind::Bool])
    );
    assert_eq!(
        module.functions[1].param_kinds,
        [ValueKind::ClassObject(circle_id), ValueKind::I64]
    );
    assert_eq!(
        module.functions[1].return_annotation,
        Some(vec![ValueKind::Object(circle_id)])
    );
    assert_eq!(module.functions[2].result_kinds, [ValueKind::I64]);
}

#[test]
fn reports_typed_direct_function_mismatches() {
    let argument = lower_source(
        "define function keep?(flag :: <boolean>) => <boolean>\n  flag\nend;\n\
             define function main()\n  keep?(1)\nend;",
    );
    assert!(has_diagnostic(
        &argument,
        DiagnosticCode::FunctionArgumentTypeMismatch,
        &[
            ("function", "keep?"),
            ("argument_index", "1"),
            ("expected", "<boolean>"),
            ("actual", "<integer>")
        ]
    ));

    let result = lower_source("define function bad() => <boolean>\n  1\nend;");
    assert!(has_diagnostic(
        &result,
        DiagnosticCode::FunctionReturnTypeMismatch,
        &[
            ("function", "bad"),
            ("expected", "<boolean>"),
            ("actual", "<integer>")
        ]
    ));
}

#[test]
fn a_branch_that_assigns_the_tested_local_is_not_refined() {
    // The branch may store any `<object>` in `x`, so the test does not
    // describe it there; one that only reads `x` is refined.
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function reset(given :: <object>) => <integer>\n  \
             let x = given;\n  \
             if (instance?(x, <circle>)) x := 0; 1 else 0 end\nend;\n\
             define function read(given :: <object>) => <integer>\n  \
             let x = given;\n  \
             if (instance?(x, <circle>)) x.radius else 0 end\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let refinement = |index: usize| {
        let Expr::If { refinement, .. } = &module.functions[index].body.result else {
            panic!("expected if");
        };
        *refinement
    };
    assert_eq!(refinement(0), None);
    assert!(module.functions[0].locals[1].assigned);
    assert!(refinement(1).is_some());
    assert!(!module.functions[1].locals[1].assigned);
}

#[test]
fn assignments_check_the_local_and_its_captures() {
    let module = lower_source(
        "define function main(p :: <integer>) => <integer>\n  \
             let n :: <integer> = 0;\n  \
             n := \"text\";\n  \
             p := 1;\n  \
             let k = 1;\n  \
             let f = method () => <integer> k end;\n  \
             let g = method () => <integer> p := 2 end;\n  \
             k := 2;\n  \
             while (k) k := 3 end;\n  \
             block (out) out := 4; 0 end;\n  \
             block (exit) let h = method () => () exit := 5 end; 0 end;\n  \
             n\nend;",
    );
    let codes = module
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect::<Vec<_>>();
    // A parameter is assignable, a block exit is not; the closure's
    // diagnostic is reported first, as its body is lowered.
    assert_eq!(
        codes,
        [
            DiagnosticCode::AssignmentTargetNotAssignable,
            DiagnosticCode::LocalAssignmentTypeMismatch,
            DiagnosticCode::AssignmentTargetNotAssignable,
        ]
    );
    // `k` and the parameter `p` are assigned and captured, so each lives
    // in a cell the closures share; `n` is assigned but never captured.
    let main = &module.functions[0];
    let local = |name: &str| {
        main.locals
            .iter()
            .find(|local| local.name == name)
            .expect("local")
    };
    assert!(local("k").shared);
    assert!(local("p").shared);
    assert!(!local("n").shared);
    assert!(module.closures[0].captures[0].shared);
    assert!(module.closures[1].captures[0].shared);
}

#[test]
fn resolves_instance_tests_casts_and_true_branch_refinement() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function radius-or-zero(x :: <object>) => <integer>\n  if (instance?(x, <circle>)) x.radius else 0 end\nend;\n\
             define function radius(x :: <object>) => <integer>\n  as(<circle>, x).radius\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle_id = class_id(&module, "<circle>");
    let Expr::If {
        condition,
        refinement,
        then_branch,
        ..
    } = &module.functions[0].body.result
    else {
        panic!("expected if");
    };
    assert!(matches!(
        condition.as_ref(),
        Expr::InstanceOf {
            class,
            ..
        } if *class == circle_id
    ));
    assert_eq!(
        *refinement,
        Some(Refinement {
            local: LocalId(0),
            kind: ValueKind::Object(circle_id),
        })
    );
    let Expr::AccessorCall { receiver, .. } = then_branch.as_ref() else {
        panic!("expected refined slot accessor");
    };
    assert!(matches!(
        receiver.as_ref(),
        Expr::Local {
            local: LocalId(0),
            result_kind,
            ..
        } if *result_kind == ValueKind::Object(circle_id)
    ));
    let Expr::AccessorCall { receiver, .. } = &module.functions[1].body.result else {
        panic!("expected cast slot accessor");
    };
    assert!(matches!(
        receiver.as_ref(),
        Expr::Cast {
            class,
            ..
        } if *class == circle_id
    ));
}

#[test]
fn scalar_instance_tests_refine_a_boxed_local_to_its_unboxed_kind() {
    let module = lower_source(
        "define function f(x :: <object>) => <integer>\n  if (instance?(x, <integer>)) x + 1 else 0 end\nend;\n\
             define function g(x :: <object>) => <double-float>\n  if (instance?(x, <double-float>)) x else 0.0 end\nend;\n\
             define function h(x :: <object>) => <single-float>\n  if (instance?(x, <single-float>)) x else 0.0f32 end\nend;\n\
             define function i(x :: <object>) => <integer>\n  if (instance?(x, <i32>)) x else 0 end\nend;\n\
             define function j(x :: <object>) => <object>\n  if (instance?(x, <real>)) x else 0 end\nend;\n\
             define function k(x :: <i32>) => <integer>\n  if (instance?(x, <integer>)) x else 0 end\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let refinement = |index: usize| {
        let Expr::If { refinement, .. } = &module.functions[index].body.result else {
            panic!("expected if");
        };
        refinement.map(|refinement| refinement.kind)
    };
    assert_eq!(refinement(0), Some(ValueKind::I64));
    assert_eq!(refinement(1), Some(ValueKind::F64));
    assert_eq!(refinement(2), Some(ValueKind::F32));
    // A limited type's members are `<integer>`s: the local is an `i64`.
    assert_eq!(refinement(3), Some(ValueKind::I64));
    // `<real>` has no single representation.
    assert_eq!(refinement(4), None);
    // An unboxed local already has a scalar kind.
    assert_eq!(refinement(5), None);
    // The then branch adds `i64`s directly instead of sending `+`.
    let Expr::If { then_branch, .. } = &module.functions[0].body.result else {
        panic!("expected if");
    };
    assert!(matches!(
        then_branch.as_ref(),
        Expr::Binary {
            kind: NumericKind::Integer,
            ..
        }
    ));
}

#[test]
fn reports_impossible_instance_tests_and_casts() {
    let instance = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
             define function main()\n  if (instance?(make(<square>, side: 2), <circle>)) 1 else 0 end\nend;",
    );
    assert!(has_diagnostic(
        &instance,
        DiagnosticCode::InstanceOfImpossible,
        &[("actual", "<square>"), ("expected", "<circle>")]
    ));

    let cast = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <square> (<object>)\n  slot side :: <integer>;\nend;\n\
             define function main()\n  as(<circle>, make(<square>, side: 2)).radius\nend;",
    );
    assert!(has_diagnostic(
        &cast,
        DiagnosticCode::CastImpossible,
        &[("actual", "<square>"), ("expected", "<circle>")]
    ));

    let primitive = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  instance?(1, <circle>)\nend;",
    );
    assert!(has_diagnostic(
        &primitive,
        DiagnosticCode::InstanceOfImpossible,
        &[("actual", "<integer>"), ("expected", "<circle>")]
    ));

    let integer = lower_source("define function main()\n  instance?(1, <integer>)\nend;");
    assert_eq!(integer.diagnostics, Vec::new());
}

#[test]
fn resolves_typed_slots_and_checks_initializers() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define class <box> (<object>)\n  slot item :: <circle>;\n  slot valid? :: <boolean>;\nend;\n\
             define function main()\n  if (make(<box>, item: make(<circle>, radius: 7), valid?: #t).valid?) make(<box>, item: make(<circle>, radius: 7), valid?: #t).item.radius else 0 end\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle_id = class_id(&module, "<circle>");
    let circle = class(&module, "<circle>");
    let box_class = class(&module, "<box>");
    assert_eq!(circle.direct_slots[0].kind, ValueKind::I64);
    assert_eq!(box_class.direct_slots[0].kind, ValueKind::Object(circle_id));
    assert_eq!(box_class.direct_slots[1].kind, ValueKind::Bool);
    assert_eq!(module.functions[0].result_kinds, [ValueKind::I64]);
}

#[test]
fn untyped_slots_default_to_object_top() {
    let module = lower_source(
        "define class <box> (<object>)\n  slot value;\n  slot flag;\nend;\n\
             define function main()\n  make(<box>, value: 7, flag: #t).value\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let box_class = class(&module, "<box>");
    assert_eq!(box_class.direct_slots[0].type_name, "<object>");
    assert_eq!(box_class.direct_slots[0].kind, ValueKind::Any);
    assert_eq!(box_class.direct_slots[0].init_keyword, "value");
    assert!(!box_class.direct_slots[0].required_init_keyword);
    assert_eq!(box_class.direct_slots[1].kind, ValueKind::Any);
    assert_eq!(module.functions[0].result_kinds, [ValueKind::Any]);
}

#[test]
fn resolves_slot_init_keywords_and_required_keywords() {
    let module = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>, required-init-keyword: r:;\n  slot cached, init-keyword: payload:;\nend;\n\
             define function main()\n  make(<circle>, r: 10, payload: #f).radius\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle = class(&module, "<circle>");
    assert_eq!(circle.direct_slots[0].init_keyword, "r");
    assert!(circle.direct_slots[0].required_init_keyword);
    assert_eq!(circle.direct_slots[1].init_keyword, "payload");
    assert!(!circle.direct_slots[1].required_init_keyword);
    assert_eq!(circle.initialization_plan.steps.len(), 2);
    assert_eq!(circle.initialization_plan.steps[0].init_keyword, "r");
    assert_eq!(circle.initialization_plan.steps[1].init_keyword, "payload");
    let Expr::AccessorCall { receiver, .. } = &module.functions[0].body.result else {
        panic!("expected accessor call");
    };
    let Expr::MakeObject {
        init_args, fields, ..
    } = receiver.as_ref()
    else {
        panic!("expected make");
    };
    assert_eq!(init_args.len(), 2);
    assert_eq!(init_args[0].keyword, "r");
    assert_eq!(init_args[0].slot, SlotId(0));
    assert_eq!(init_args[1].keyword, "payload");
    assert_eq!(init_args[1].slot, SlotId(1));
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].slot, SlotId(0));
    assert_eq!(fields[0].source, FieldInitSource::Explicit);
    assert_eq!(fields[1].slot, SlotId(1));
    assert_eq!(fields[1].source, FieldInitSource::Explicit);
    assert_eq!(module.functions[0].result_kinds, [ValueKind::I64]);
}

#[test]
fn resolves_slot_init_values_and_constant_metadata() {
    let module = lower_source(
        "define class <circle> (<object>)\n  constant slot radius :: <integer>, init-keyword: r:, init-value: 10;\n  slot cached, init-value: #t;\nend;\n\
             define function main()\n  make(<circle>).radius\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let circle = class(&module, "<circle>");
    let radius = &circle.direct_slots[0];
    assert_eq!(radius.init_keyword, "r");
    assert!(!radius.required_init_keyword);
    assert_eq!(radius.allocation, SlotAllocation::Instance);
    assert_eq!(radius.mutability, SlotMutability::Constant);
    assert!(matches!(
        radius.init_value,
        Some(Expr::ConstI64 { value: 10, .. })
    ));
    let cached = &circle.direct_slots[1];
    assert_eq!(cached.kind, ValueKind::Any);
    assert_eq!(cached.mutability, SlotMutability::Mutable);
    assert!(matches!(
        cached.init_value,
        Some(Expr::ConstBool { value: true, .. })
    ));
    let plan = &circle.initialization_plan;
    assert_eq!(plan.steps.len(), 2);
    assert!(!plan.steps[0].required_init_keyword);
    assert!(plan.steps[0].has_default);
    assert!(!plan.steps[1].required_init_keyword);
    assert!(plan.steps[1].has_default);

    let Expr::AccessorCall { receiver, .. } = &module.functions[0].body.result else {
        panic!("expected accessor call");
    };
    let Expr::MakeObject {
        init_args, fields, ..
    } = receiver.as_ref()
    else {
        panic!("expected defaulted make");
    };
    assert!(init_args.is_empty());
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].source, FieldInitSource::Default);
    assert!(matches!(fields[0].value, Expr::ConstI64 { value: 10, .. }));
    assert_eq!(fields[1].source, FieldInitSource::Default);
    assert!(matches!(
        fields[1].value,
        Expr::ConstBool { value: true, .. }
    ));
}

#[test]
fn make_records_init_args_and_explicit_overrides() {
    let module = lower_source(
        "define class <shape> (<object>)\n  slot x :: <integer>, init-value: 1;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<point>, x: 7).x\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let Expr::AccessorCall { receiver, .. } = &module.functions[0].body.result else {
        panic!("expected accessor call");
    };
    let Expr::MakeObject {
        init_args, fields, ..
    } = receiver.as_ref()
    else {
        panic!("expected make");
    };
    assert_eq!(init_args.len(), 1);
    assert_eq!(init_args[0].keyword, "x");
    assert_eq!(init_args[0].slot, SlotId(0));
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].slot, SlotId(0));
    assert_eq!(fields[0].source, FieldInitSource::Explicit);
    assert!(matches!(fields[0].value, Expr::ConstI64 { value: 7, .. }));
    assert_eq!(fields[1].slot, SlotId(1));
    assert_eq!(fields[1].source, FieldInitSource::Default);
    assert!(matches!(fields[1].value, Expr::ConstI64 { value: 2, .. }));
}

#[test]
fn reports_slot_type_errors() {
    let mismatch = lower_source(
        "define class <flag> (<object>)\n  slot valid? :: <boolean>;\nend;\n\
             define function main()\n  make(<flag>, valid?: 1)\nend;",
    );
    assert!(has_diagnostic(
        &mismatch,
        DiagnosticCode::SlotInitializerTypeMismatch,
        &[
            ("slot", "valid?"),
            ("expected", "<boolean>"),
            ("actual", "<integer>")
        ]
    ));

    let unresolved = lower_source(
        "define class <bad> (<object>)\n  slot cause :: <missing>;\nend;\n\
             define function main()\n  1\nend;",
    );
    assert!(has_diagnostic(
        &unresolved,
        DiagnosticCode::UnresolvedClass,
        &[("class", "<missing>")]
    ));

    let bad_default = lower_source(
        "define class <flag> (<object>)\n  slot valid? :: <boolean>, init-value: 1;\nend;\n\
             define function main()\n  make(<flag>)\nend;",
    );
    assert!(has_diagnostic(
        &bad_default,
        DiagnosticCode::SlotDefaultTypeMismatch,
        &[
            ("slot", "valid?"),
            ("expected", "<boolean>"),
            ("actual", "<integer>")
        ]
    ));
}

#[test]
fn reports_slot_keyword_construction_errors() {
    let missing = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>, required-init-keyword: r:;\nend;\n\
             define function main()\n  make(<circle>)\nend;",
    );
    assert!(has_diagnostic(
        &missing,
        DiagnosticCode::MissingRequiredInitKeyword,
        &[("keyword", "r:"), ("slot", "radius")]
    ));

    let inherited_missing = lower_source(
        "define class <shape> (<object>)\n  slot x :: <integer>, required-init-keyword: x:;\nend;\n\
             define class <point> (<shape>)\n  slot y :: <integer>, init-value: 2;\nend;\n\
             define function main()\n  make(<point>)\nend;",
    );
    assert!(has_diagnostic(
        &inherited_missing,
        DiagnosticCode::MissingRequiredInitKeyword,
        &[("keyword", "x:"), ("slot", "x")]
    ));

    let unknown = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>, init-keyword: r:;\nend;\n\
             define function main()\n  make(<circle>, radius: 10)\nend;",
    );
    assert!(has_diagnostic(
        &unknown,
        DiagnosticCode::UnknownInitKeyword,
        &[("class", "<circle>"), ("keyword", "radius:")]
    ));

    let duplicate = lower_source(
        "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main()\n  make(<circle>, radius: 10, radius: 11)\nend;",
    );
    assert!(has_diagnostic(
        &duplicate,
        DiagnosticCode::DuplicateInitKeyword,
        &[("keyword", "radius:")]
    ));
}

#[test]
fn checks_booleans_comparisons_and_if_kinds() {
    let module = lower_source(
        "define function nonnegative(x :: <integer>)\n  x >= 0\nend;\n\
             define function main(x :: <integer>)\n  if (nonnegative(x)) x else 0 - x end\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    assert_eq!(module.functions[0].result_kinds, [ValueKind::Bool]);
    assert_eq!(module.functions[1].result_kinds, [ValueKind::I64]);
    let Expr::If { condition, .. } = &module.functions[1].body.result else {
        panic!("expected if expression");
    };
    assert!(matches!(
        condition.as_ref(),
        Expr::DirectCall {
            function: FunctionId(0),
            ..
        }
    ));
}

#[test]
fn union_types_resolve_to_their_kinds() {
    let module = lower_source(
        "define class <a> (<object>) end;\n\
             define class <b> (<a>) end;\n\
             define function f(o, \
               x :: false-or(<a>), \
               b :: false-or(<boolean>), \
               one :: type-union(<a>), \
               n :: type-union(<i32>, <integer>), \
               sub :: type-union(<b>, <a>), \
               s :: singleton(#t)) => <integer>\n  \
             let checked :: false-or(<a>) = o;\n  \
             let made :: false-or(<a>) = make(<a>);\n  \
             0\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let a = module
        .classes
        .iter()
        .find(|class| class.name == "<a>")
        .map(|class| class.id)
        .expect("class <a>");
    let function = &module.functions[0];
    let kind = |name: &str| {
        function
            .locals
            .iter()
            .find(|local| local.name == name)
            .map(|local| local.kind)
    };
    // A union some kind holds exactly is that kind; the others are
    // unions of the module, each interned once.
    assert_eq!(kind("x"), Some(ValueKind::Union(UnionId(0))));
    assert_eq!(kind("checked"), Some(ValueKind::Union(UnionId(0))));
    assert_eq!(kind("b"), Some(ValueKind::Bool));
    assert_eq!(kind("one"), Some(ValueKind::Object(a)));
    assert_eq!(kind("n"), Some(ValueKind::I64));
    assert_eq!(kind("sub"), Some(ValueKind::Object(a)));
    assert_eq!(kind("s"), Some(ValueKind::Union(UnionId(1))));
    assert_eq!(
        module.unions,
        [
            TypeObject::false_or(TypeObject::Class(a)),
            TypeObject::Singleton(SingletonValue::Boolean(true))
        ]
    );
    // An `<object>` meeting the declaration is checked; an `<a>` is one
    // of its values already.
    let values = function
        .body
        .lets()
        .map(|binding| &binding.value)
        .collect::<Vec<_>>();
    assert!(matches!(
        values[0],
        Expr::CheckUnion {
            union: UnionId(0),
            ..
        }
    ));
    assert!(matches!(values[1], Expr::MakeObject { .. }));
}

#[test]
fn untyped_lets_hold_every_value_bound_to_them() {
    let module = lower_source(
        "define function main() => <integer>\n  \
             let n = 0;\n  \
             while (n < 3) n := n + 1 end;\n  \
             let result = #f;\n  \
             result := n;\n  \
             let text = \"\";\n  \
             text := later(text);\n  \
             let shared = 1;\n  \
             let set = method (value) shared := value end;\n  \
             set(\"s\");\n  \
             n\nend;\n\
             define function later(s :: <string>) s end;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let main = &module.functions[0];
    let kind = |name: &str| {
        main.locals
            .iter()
            .find(|local| local.name == name)
            .map(|local| local.kind)
    };
    // A counter stays an `<integer>`, an accumulator starting as `#f`
    // holds an `<object>`, and a local a closure assigns another type
    // widens too. A callee's provisional result, before its own
    // inference settles, never widens one.
    assert_eq!(kind("n"), Some(ValueKind::I64));
    assert_eq!(kind("result"), Some(ValueKind::Any));
    assert!(matches!(kind("text"), Some(ValueKind::String(_))));
    assert_eq!(kind("shared"), Some(ValueKind::Any));
}

#[test]
fn any_value_is_a_test() {
    let module = lower_source(
        "define function main(x, n :: <integer>, b :: <boolean>)\n  \
             if (x) 1 elseif (n) 2 elseif (b) 3 else 4 end\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    // An `<object>` tests `~== #f`, an `<integer>` is always true, and a
    // `<boolean>` is its own test.
    let Expr::If {
        condition,
        else_branch,
        ..
    } = &module.functions[0].body.result
    else {
        panic!("expected if expression");
    };
    assert!(matches!(
        condition.as_ref(),
        Expr::If { condition, .. } if matches!(condition.as_ref(), Expr::Identical { .. })
    ));
    let Expr::If {
        condition,
        else_branch,
        ..
    } = else_branch.as_ref()
    else {
        panic!("expected elseif");
    };
    assert!(matches!(
        condition.as_ref(),
        Expr::Block { body, .. } if matches!(body.result, Expr::ConstBool { value: true, .. })
    ));
    let Expr::If { condition, .. } = else_branch.as_ref() else {
        panic!("expected elseif");
    };
    assert!(matches!(condition.as_ref(), Expr::Local { .. }));
}

#[test]
fn arms_of_different_kinds_join_at_object() {
    let module = lower_source(
        "define class <shape> (<object>) end;\n\
             define function scalar(x)\n  if (x = 0) #t else 3 end\nend;\n\
             define function object(x)\n  if (x = 0) make(<shape>) else 3 end\nend;\n\
             define function callable(x)\n  if (x = 0) scalar else object end\nend;\n\
             define function same(x)\n  if (x = 0) 1 else 3 end\nend;",
    );
    assert_eq!(module.diagnostics, Vec::new());
    let results = module
        .functions
        .iter()
        .map(|function| function.result_kinds.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [
            vec![ValueKind::Any],
            vec![ValueKind::Any],
            vec![ValueKind::Callable],
            vec![ValueKind::I64]
        ]
    );
}

#[test]
fn resolves_signal_handle_and_restart() {
    let module = lower_source(
        "define class <bad> (<object>)\n  slot fallback :: <integer>;\nend;\n\
             define function main()\n  handle signal(make(<bad>, fallback: 42)) with restart e :: <bad> e.fallback end\nend;",
    );

    assert_eq!(module.diagnostics, Vec::new());
    let bad_id = class_id(&module, "<bad>");
    assert_eq!(module.functions[0].result_kinds, [ValueKind::I64]);
    let Expr::Handle { body, restart, .. } = &module.functions[0].body.result else {
        panic!("expected handle expression");
    };
    assert_eq!(restart.specializer, bad_id);
    assert_eq!(restart.result_kinds, [ValueKind::I64]);
    let condition_local = restart
        .condition_local
        .expect("restart should bind condition object");
    assert_eq!(
        module.functions[0].locals[condition_local.0 as usize].kind,
        ValueKind::Object(bad_id)
    );
    assert!(matches!(
        restart.body.as_ref(),
        Expr::AccessorCall {
            receiver,
            class,
            slot: SlotId(0),
            ..
        } if *class == bad_id
            && matches!(receiver.as_ref(), Expr::Local { local, .. } if *local == condition_local)
    ));
    assert!(matches!(
        body.as_ref(),
        Expr::Signal {
            condition_class,
            result_kinds,
            ..
        } if *condition_class == bad_id && result_kinds == &[ValueKind::I64]
    ));
}

#[test]
fn restart_condition_binding_is_handler_scoped() {
    let module = lower_source(
        "define class <bad> (<object>)\n  slot fallback :: <integer>;\nend;\n\
             define function main()\n  let recovered = handle signal(make(<bad>, fallback: 0)) with restart e :: <bad> e.fallback end;\n  e.fallback\nend;",
    );

    assert!(has_diagnostic(
        &module,
        DiagnosticCode::UnresolvedLocal,
        &[("local", "e")]
    ));
}

#[test]
fn reports_invalid_signal_and_restart_uses() {
    let dynamic = lower_source(
        "define class <bad> (<object>)\n  slot fallback :: <integer>;\nend;\n\
             define function main()\n  signal(make(<bad>, fallback: 0))\nend;",
    );
    assert!(
        dynamic.diagnostics.is_empty(),
        "a signal outside any lexical handler is searched for at run time"
    );

    let float_branch = lower_source(
        "define class <bad> (<object>)\nend;\n\
             define function pick(x :: <double-float>)\n  if (x < 0.0) signal(make(<bad>)) else x end\nend;",
    );
    assert!(
        float_branch.diagnostics.is_empty(),
        "a diverging signal adopts its sibling branch's kinds: {:?}",
        float_branch.diagnostics
    );

    let joined_restart = lower_source(
        "define class <bad> (<object>)\n  slot fallback :: <integer>;\nend;\n\
             define function main()\n  handle 1 with restart <bad> #f end\nend;",
    );
    assert_eq!(joined_restart.diagnostics, Vec::new());
    assert_eq!(joined_restart.functions[0].result_kinds, [ValueKind::Any]);
}

#[test]
fn reports_unresolved_names() {
    let module = lower_source("define function main()\n  missing(x)\nend;");
    assert_eq!(module.diagnostics.len(), 2);
    assert!(has_diagnostic(
        &module,
        DiagnosticCode::UnresolvedFunctionOrGeneric,
        &[("callee", "missing")]
    ));
    assert!(has_diagnostic(
        &module,
        DiagnosticCode::UnresolvedLocal,
        &[("local", "x")]
    ));
}

#[test]
fn unresolved_hyphenated_names_suggest_the_spaced_form() {
    let hint = |body: &str| {
        let module = lower_source(&format!(
            "define constant $limit = 3;\n\
                 define function main()\n  let x = 10;\n  let a = 7;\n  {body}\nend;"
        ));
        assert_eq!(module.diagnostics.len(), 1, "{:?}", module.diagnostics);
        let diagnostic = &module.diagnostics[0];
        let spaced = diagnostic
            .args
            .iter()
            .find(|arg| arg.name == "spaced")
            .map(|arg| arg.value.render());
        (diagnostic.code, spaced)
    };
    let spaced = |text: &str| {
        (
            DiagnosticCode::UnresolvedHyphenatedLocal,
            Some(text.to_string()),
        )
    };

    assert_eq!(hint("x-1"), spaced("x - 1"));
    assert_eq!(hint("a-x"), spaced("a - x"));
    assert_eq!(hint("$limit-1"), spaced("$limit - 1"));
    assert_eq!(hint("x-2i32"), spaced("x - 2i32"));
    // A closure sees `x` in its enclosing scope.
    assert_eq!(hint("method() x-1 end"), spaced("x - 1"));
    // Without a bound name on the left and an operand on the right, it
    // is an ordinary unresolved local.
    assert_eq!(hint("y-1"), (DiagnosticCode::UnresolvedLocal, None));
    assert_eq!(hint("x-y"), (DiagnosticCode::UnresolvedLocal, None));
    assert_eq!(hint("x--1"), (DiagnosticCode::UnresolvedLocal, None));
    assert_eq!(hint("x-"), (DiagnosticCode::UnresolvedLocal, None));
}

#[test]
fn method_origin_session_distinguishes_mutation_sequence() {
    let first = MethodOrigin::Session { sequence: 0 };
    let same = MethodOrigin::Session { sequence: 0 };
    let later = MethodOrigin::Session { sequence: 7 };

    assert_eq!(first, same);
    assert_ne!(first, later);
    assert_ne!(first, MethodOrigin::Source);
    assert_ne!(
        first,
        MethodOrigin::SlotSetter {
            class: ClassId(1),
            slot: SlotId(0),
        }
    );

    let copied = first;
    assert_eq!(copied, first);
}

const SHAPES: &str = "define class <shape> (<object>)\nend;\n\
         define class <circle> (<shape>)\n  slot radius :: <integer>;\nend;\n\
         define function radius-of(c :: <circle>) => <integer>\n  c.radius\nend;\n\
         define function size-of(s :: <shape>) => <integer>\n  1\nend;\n\
         define function circle-of(x :: <integer>) => <circle>\n  make(<circle>, radius: x)\nend;\n\
         define function shape-of(x :: <integer>) => <shape>\n  make(<circle>, radius: x)\nend;\n";

fn lower_shapes(rest: &str) -> Module {
    lower_source(&format!("{SHAPES}{rest}"))
}

#[test]
fn callable_parameters_are_contravariant_everywhere_signatures_meet() {
    let parameter = [
        ("expected", "callable(<shape>) => <integer>"),
        ("actual", "callable(<circle>) => <integer>"),
        ("index", "1"),
        ("accepted", "<circle>"),
        ("passed", "<shape>"),
    ];
    for site in [
        "define function f(g :: callable(<shape>) => <integer>)\n  1\nend;\n\
             define function main()\n  f(radius-of)\nend;",
        "define function f(g :: callable(<shape>) => <integer>)\n  1\nend;\n\
             define function main()\n  (f)(radius-of)\nend;",
        "define function main()\n  let g :: callable(<shape>) => <integer> = radius-of;\n  1\nend;",
        "define function two()\n  values(radius-of, 1)\nend;\n\
             define function main()\n  let (g :: callable(<shape>) => <integer>, n :: <integer>) = two();\n  n\nend;",
        "define constant k :: callable(<shape>) => <integer> = radius-of;\n\
             define function main()\n  1\nend;",
    ] {
        let module = lower_shapes(site);
        assert_eq!(
            module.diagnostics.len(),
            1,
            "{site}: {:?}",
            module.diagnostics
        );
        assert!(
            has_diagnostic(
                &module,
                DiagnosticCode::CallableParameterVariance,
                &parameter
            ),
            "{site}: {:?}",
            module.diagnostics
        );
    }

    let widened = lower_shapes(
        "define function f(g :: callable(<circle>) => <integer>)\n  1\nend;\n\
             define function main()\n  let g :: callable(<circle>) => <integer> = size-of;\n  f(size-of)\nend;",
    );
    assert!(widened.diagnostics.is_empty(), "{:?}", widened.diagnostics);
}

#[test]
fn callable_results_are_covariant() {
    let wider = lower_shapes(
        "define function main()\n  let g :: callable(<integer>) => <circle> = shape-of;\n  1\nend;",
    );
    assert!(has_diagnostic(
        &wider,
        DiagnosticCode::CallableResultVariance,
        &[
            ("expected", "callable(<integer>) => <circle>"),
            ("actual", "callable(<integer>) => <shape>"),
            ("index", "1"),
            ("returned", "<shape>"),
            ("relied", "<circle>"),
        ]
    ));

    let narrower = lower_shapes(
        "define function main()\n  let g :: callable(<integer>) => <shape> = circle-of;\n  1\nend;",
    );
    assert!(
        narrower.diagnostics.is_empty(),
        "{:?}",
        narrower.diagnostics
    );
}

#[test]
fn callable_signatures_keep_register_types() {
    // `<object>` is boxed and a class is not, so no signature names one
    // for the other, though the subtyping alone would allow it.
    let boxed = lower_shapes(
        "define function f(g :: callable(<integer>) => <object>)\n  1\nend;\n\
             define function main()\n  f(circle-of)\nend;",
    );
    assert!(has_diagnostic(
        &boxed,
        DiagnosticCode::FunctionArgumentTypeMismatch,
        &[
            ("expected", "callable(<integer>) => <object>"),
            ("actual", "callable(<integer>) => <circle>"),
        ]
    ));
}

#[test]
fn calls_through_callable_values_cast_class_results() {
    let module = lower_shapes(
        "define function through(g :: callable(<integer>) => <circle>) => <integer>\n  \
               let picked :: <circle> = block (return)\n    return(circle-of(2))\n  end;\n  \
               g(1).radius + picked.radius\nend;",
    );
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    let circle = module
        .classes
        .iter()
        .find(|class| class.name == "<circle>")
        .expect("circle class")
        .id;
    let through = module
        .functions
        .iter()
        .find(|function| function.name == "through")
        .expect("through function");
    let rendered = format!("{:?}", through.body);
    // `g` returns whatever it was handed, so its result is cast; the exit
    // procedure never returns, so its call is not.
    assert_eq!(rendered.matches("Cast {").count(), 1, "{rendered}");
    let Expr::Binary { lhs, .. } = &through.body.result else {
        panic!("expected an addition: {rendered}");
    };
    let Expr::AccessorCall { receiver, .. } = lhs.as_ref() else {
        panic!("expected a slot read: {rendered}");
    };
    assert!(matches!(
        receiver.as_ref(),
        Expr::Cast { class, value, .. }
            if *class == circle
                && matches!(
                    value.as_ref(),
                    Expr::CallableCall { result_kinds, .. }
                        if result_kinds == &[ValueKind::Object(OBJECT_CLASS_ID)]
                )
    ));
}

#[test]
fn callable_annotations_reach_contracts_slots_and_nested_signatures() {
    let module = lower_shapes(
        "define class <holder> (<object>)\n  \
             slot measure :: callable(<shape>) => <integer>, init-keyword: measure:;\nend;\n\
             define generic chooser(s :: <shape>) => callable(<shape>) => <integer>;\n\
             define method chooser(s :: <shape>) => callable(<shape>) => <integer>\n  size-of\nend;\n\
             define function apply-to(f :: callable(callable(<shape>) => <integer>) => <integer>) => <integer>\n  \
             f(size-of)\nend;",
    );
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
    let holder = class(&module, "<holder>");
    let measure = CallableSignature::flat(
        vec![ValueKind::Object(class_id(&module, "<shape>"))],
        vec![ValueKind::I64],
    );
    assert_eq!(
        holder.direct_slots[0].callable_signature.as_ref(),
        Some(&measure)
    );
    assert_eq!(
        holder.direct_slots[0].type_name,
        "callable(<shape>) => <integer>"
    );
    let shown = |definition| {
        let contract = module.contract(definition).expect("contract");
        contract
            .params
            .iter()
            .chain(&contract.results)
            .map(|value| value.display(&module).to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shown(
            module
                .generics
                .iter()
                .find(|g| g.name == "chooser")
                .expect("generic")
                .definition
        ),
        ["<shape>", "callable(<shape>) => <integer>"]
    );
    assert_eq!(
        shown(function(&module, "apply-to").definition),
        [
            "callable(callable(<shape>) => <integer>) => <integer>",
            "<integer>"
        ]
    );
}

#[test]
fn nested_callable_signatures_compare_by_variance() {
    // Callers of `g` may hand it a callable of `<circle>`, but
    // `apply-to` calls its argument with any `<shape>`.
    let module = lower_shapes(
        "define function apply-to(f :: callable(<shape>) => <integer>) => <integer>\n  \
             f(make(<circle>, radius: 1))\nend;\n\
             define function main()\n  \
             let g :: callable(callable(<circle>) => <integer>) => <integer> = apply-to;\n  0\nend;",
    );
    assert!(has_diagnostic(
        &module,
        DiagnosticCode::CallableParameterVariance,
        &[
            ("accepted", "callable(<shape>) => <integer>"),
            ("passed", "callable(<circle>) => <integer>")
        ]
    ));
    // The wider nested parameter is accepted.
    let module = lower_shapes(
        "define function apply-to(f :: callable(<circle>) => <integer>) => <integer>\n  \
             f(make(<circle>, radius: 1))\nend;\n\
             define function main()\n  \
             let g :: callable(callable(<shape>) => <integer>) => <integer> = apply-to;\n  g(size-of)\nend;",
    );
    assert!(module.diagnostics.is_empty(), "{:?}", module.diagnostics);
}
