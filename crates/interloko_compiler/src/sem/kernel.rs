//! Built-in functions, kernel library methods, collections, text, floats, and intrinsics.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::ast::{self, KERNEL_VALUES};
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::{AstNodeId, DefinitionId, DefinitionKind};
use crate::syntax::Span;
use interloko_model::sealing::Sealing;

use super::*;

/// The discriminator of the definitions a built-in's value is made of: its
/// hidden kernel function, or its built-in generic and kernel methods.
pub(super) const BUILT_IN_DISCRIMINATOR: &str = "built-in";

/// The tag of the syntax a built-in's value calls it with.
pub(super) const BUILT_IN_TAG: u64 = 0x0062_7569_6c74_696e;

/// The parameters of a built-in's value, in order.
pub(super) const BUILT_IN_PARAMS: &[&str] = &["a", "b", "c", "d"];

pub(super) fn intrinsic_for_name(name: &str) -> Option<Intrinsic> {
    Some(match name {
        "object-class" => Intrinsic::ObjectClass,
        "class-name" => Intrinsic::ClassName,
        "class-direct-superclass" => Intrinsic::ClassDirectSuperclass,
        "class-direct-slots" => Intrinsic::ClassDirectSlots,
        "class-effective-slots" => Intrinsic::ClassEffectiveSlots,
        "slot-name" => Intrinsic::SlotName,
        "slot-type" => Intrinsic::SlotType,
        "slot-init-keyword" => Intrinsic::SlotInitKeyword,
        "slot-mutable?" => Intrinsic::SlotMutable,
        "slot-getter" => Intrinsic::SlotGetter,
        "slot-setter" => Intrinsic::SlotSetter,
        "generic-function-name" => Intrinsic::GenericFunctionName,
        "generic-function-methods" => Intrinsic::GenericFunctionMethods,
        "method-generic-function" => Intrinsic::MethodGenericFunction,
        "method-specializers" => Intrinsic::MethodSpecializers,
        "key-exists?" => Intrinsic::TableKeyExists,
        "pair" => Intrinsic::ListPair,
        "head" => Intrinsic::ListHead,
        "tail" => Intrinsic::ListTail,
        "head-setter" => Intrinsic::ListHeadSetter,
        "tail-setter" => Intrinsic::ListTailSetter,
        "remove-key!" => Intrinsic::TableRemoveKey,
        // The kernel's iteration protocol methods call these; a `%` cannot
        // appear in a source name, so no program can call or shadow them.
        "%collection-size" => Intrinsic::CollectionSize,
        "%vector-element" => Intrinsic::VectorElement,
        "%vector-element-setter" => Intrinsic::VectorElementSetter,
        "%vector-constant?" => Intrinsic::VectorConstant,
        "%table-element-setter" => Intrinsic::TableElementSetter,
        "%table-version" => Intrinsic::TableVersion,
        "%table-positions" => Intrinsic::TablePositions,
        "%table-next-position" => Intrinsic::TableNextPosition,
        "%table-position-key" => Intrinsic::TablePositionKey,
        "%table-position-value" => Intrinsic::TablePositionValue,
        "%start-position" => Intrinsic::Text(TextFunction::StartPosition),
        "%end-position" => Intrinsic::Text(TextFunction::EndPosition),
        "%next-position" => Intrinsic::Text(TextFunction::NextPosition),
        "%string-element" => Intrinsic::Text(TextFunction::StringElement),
        name if name.starts_with('%') => {
            return IntegerDivision::ALL
                .iter()
                .find(|function| integer_division_name(**function) == name)
                .map(|function| Intrinsic::IntegerDivision(*function));
        }
        "float-to-string" => Intrinsic::FloatToString,
        "integer-to-string" => Intrinsic::IntegerToString,
        "concatenate" => Intrinsic::Concatenate,
        "instance?" => Intrinsic::InstanceOfType,
        "limited-integer-base" => Intrinsic::LimitedIntegerBase,
        "limited-integer-min" => Intrinsic::LimitedIntegerMin,
        "limited-integer-max" => Intrinsic::LimitedIntegerMax,
        "subclass-type-class" => Intrinsic::SubclassTypeClass,
        "type-name" => Intrinsic::TypeName,
        "byte-offset" => Intrinsic::PositionToInteger,
        _ => return None,
    })
}

pub(super) const fn intrinsic_arity(intrinsic: Intrinsic) -> usize {
    match intrinsic {
        Intrinsic::ObjectClass
        | Intrinsic::ClassName
        | Intrinsic::ClassDirectSuperclass
        | Intrinsic::ClassDirectSlots
        | Intrinsic::ClassEffectiveSlots
        | Intrinsic::SlotName
        | Intrinsic::SlotType
        | Intrinsic::SlotInitKeyword
        | Intrinsic::SlotMutable
        | Intrinsic::SlotGetter
        | Intrinsic::SlotSetter
        | Intrinsic::GenericFunctionName
        | Intrinsic::GenericFunctionMethods
        | Intrinsic::MethodGenericFunction
        | Intrinsic::MethodSpecializers
        | Intrinsic::CollectionSize
        | Intrinsic::LimitedIntegerBase
        | Intrinsic::LimitedIntegerMin
        | Intrinsic::LimitedIntegerMax
        | Intrinsic::SubclassTypeClass
        | Intrinsic::TypeName => 1,
        Intrinsic::VectorElement
        | Intrinsic::StretchyAdd
        | Intrinsic::TableElement
        | Intrinsic::TableKeyExists
        | Intrinsic::TableRemoveKey
        | Intrinsic::Concatenate
        | Intrinsic::InstanceOfType => 2,
        Intrinsic::VectorElementOr
        | Intrinsic::VectorElementSetter
        | Intrinsic::TableElementOr
        | Intrinsic::TableElementSetter => 3,
        Intrinsic::MakeVector | Intrinsic::MakeStretchyVector => 2,
        Intrinsic::MakeTable => 0,
        Intrinsic::Text(function) => function.params().len(),
        Intrinsic::CharCompare(_)
        | Intrinsic::PositionCompare(_)
        | Intrinsic::IntegerDivision(_)
        | Intrinsic::StringStep => 2,
        Intrinsic::CharToInteger | Intrinsic::PositionToInteger => 1,
        Intrinsic::TableVersion | Intrinsic::TablePositions => 1,
        Intrinsic::TablePositionValue | Intrinsic::TablePositionKey => 3,
        Intrinsic::VectorConstant => 1,
        Intrinsic::TableNextPosition => 3,
        Intrinsic::Unsupplied | Intrinsic::KeywordAbsent | Intrinsic::EmptyList => 0,
        Intrinsic::FloatToString | Intrinsic::IntegerToString => 1,
        Intrinsic::ListHead | Intrinsic::ListTail => 1,
        Intrinsic::ListPair | Intrinsic::ListHeadSetter | Intrinsic::ListTailSetter => 2,
    }
}

pub(super) fn intrinsic_expected_name(intrinsic: Intrinsic, index: usize) -> &'static str {
    match (intrinsic, index) {
        (Intrinsic::ObjectClass, 0) => "<object>",
        (
            Intrinsic::ClassName
            | Intrinsic::ClassDirectSuperclass
            | Intrinsic::ClassDirectSlots
            | Intrinsic::ClassEffectiveSlots,
            0,
        ) => "<class>",
        (
            Intrinsic::SlotName
            | Intrinsic::SlotType
            | Intrinsic::SlotInitKeyword
            | Intrinsic::SlotMutable
            | Intrinsic::SlotGetter
            | Intrinsic::SlotSetter,
            0,
        ) => "<slot-descriptor>",
        (Intrinsic::GenericFunctionName | Intrinsic::GenericFunctionMethods, 0) => {
            "<generic-function>"
        }
        (Intrinsic::MethodGenericFunction | Intrinsic::MethodSpecializers, 0) => "<method>",
        (Intrinsic::CollectionSize, 0) => "<vector> or <table>",
        (Intrinsic::VectorElement | Intrinsic::VectorElementOr, 0)
        | (Intrinsic::VectorElementSetter, 1) => "<vector>",
        (Intrinsic::StretchyAdd, 0) => "<stretchy-vector>",
        (
            Intrinsic::TableVersion
            | Intrinsic::TablePositions
            | Intrinsic::TableNextPosition
            | Intrinsic::TablePositionValue
            | Intrinsic::TablePositionKey,
            0,
        ) => "<table>",
        (
            Intrinsic::TableNextPosition
            | Intrinsic::TablePositionValue
            | Intrinsic::TablePositionKey,
            _,
        ) => "<integer>",
        (Intrinsic::VectorConstant, 0) => "<vector>",
        (
            Intrinsic::TableElement
            | Intrinsic::TableElementOr
            | Intrinsic::TableKeyExists
            | Intrinsic::TableRemoveKey,
            0,
        )
        | (Intrinsic::TableElementSetter, 1) => "<table>",
        (Intrinsic::VectorElement | Intrinsic::VectorElementOr, 1)
        | (Intrinsic::VectorElementSetter, 2)
        | (Intrinsic::MakeVector | Intrinsic::MakeStretchyVector, 0)
        | (Intrinsic::IntegerToString, 0) => "<integer>",
        (Intrinsic::FloatToString, 0) => "<float>",
        (Intrinsic::Concatenate, _) => "<string>",
        (Intrinsic::InstanceOfType, 1) | (Intrinsic::TypeName, 0) => "<type>",
        (
            Intrinsic::LimitedIntegerBase
            | Intrinsic::LimitedIntegerMin
            | Intrinsic::LimitedIntegerMax,
            0,
        ) => "<limited-integer>",
        (Intrinsic::SubclassTypeClass, 0) => "<subclass-type>",
        (Intrinsic::Text(function), index) => function
            .params()
            .get(index)
            .map_or("<object>", |kind| text::text_kind_name(*kind)),
        (Intrinsic::CharCompare(_) | Intrinsic::CharToInteger, _) => "<character>",
        (Intrinsic::PositionCompare(_) | Intrinsic::PositionToInteger, _) => "<string-position>",
        (Intrinsic::IntegerDivision(_), _) => "<integer>",
        (Intrinsic::ListHead | Intrinsic::ListTail, 0) => "<list>",
        (Intrinsic::ListHeadSetter | Intrinsic::ListTailSetter, 1) => "<pair>",
        _ => "<object>",
    }
}

/// Returns the result category of a float builtin call: `<boolean>` for
/// predicates, otherwise the arguments' shared float format.
pub(super) fn float_call_kind(
    builtin: FloatBuiltin,
    args: &[Expr],
    kind_of: impl Fn(&Expr) -> ValueKind,
) -> ValueKind {
    match builtin.result_kind() {
        ValueKind::F64 if args.first().map(kind_of) == Some(ValueKind::F32) => ValueKind::F32,
        kind => kind,
    }
}

/// The hidden locals a division such as `floor/` binds its operands to,
/// suffixed with where the call starts. Their names have a space, so source
/// cannot name them.
pub(super) const DIVISION_DIVIDEND_LOCAL: &str = "division dividend";

pub(super) const DIVISION_DIVISOR_LOCAL: &str = "division divisor";

/// The kernel-only name a division's lowering calls for one of its
/// results, such as `%floor/-quotient`. A `%` cannot appear in a source
/// name, so no program can call or shadow it.
pub(super) fn integer_division_name(function: IntegerDivision) -> String {
    let part = if function.remainder {
        "remainder"
    } else {
        "quotient"
    };
    format!("%{}-{part}", function.rounding.name())
}

/// The hidden local `copy-sequence` and `starts-with?` bind their string
/// to, suffixed with where the call starts. Its name has a space, so source
/// cannot name it.
pub(super) const TEXT_STRING_LOCAL: &str = "text string";

impl Lowering {
    /// Lowers a call of `callee`, a built-in of the kernel's, since no
    /// binding or definition of the program takes its name.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_built_in_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        if let Some(function) = CollectionFunction::from_name(callee)
            .or_else(|| CollectionFunction::from_kernel_name(callee))
        {
            return self.lower_collection_call(ctx, id, function, args, keywords, span);
        }
        match callee {
            "copy-sequence" | "starts-with?" => {
                return self.lower_keyword_text_call(ctx, id, callee, args, keywords, span);
            }
            "string-to-integer" => {
                return self.lower_string_to_integer(ctx, id, args, keywords, span);
            }
            "make" => return self.lower_make_call(ctx, args, keywords, span),
            "limited" => {
                // `limited(…)` that writes a type is a type literal; this
                // one does not.
                for arg in args {
                    let _ = self.lower_expr(ctx, arg);
                }
                for keyword in keywords {
                    let _ = self.lower_expr(ctx, &keyword.value);
                }
                ctx.diagnostics.push(Diagnostic::error(
                    span,
                    DiagnosticCode::AstInvalidTypeLiteral,
                ));
                return Expr::Error { span };
            }
            _ => {}
        }
        // No other built-in takes keyword arguments.
        for keyword in keywords {
            ctx.diagnostics
                .push(Self::unexpected_keyword(callee, keyword));
        }
        if let Some(rounding) = Rounding::from_name(callee) {
            return self.lower_integer_division(ctx, id, rounding, args, span, expected_results);
        }
        match callee {
            "apply" => return self.lower_apply(ctx, id, args, expected_results, span),
            "list" | ast::KERNEL_LIST => {
                let elements = args
                    .iter()
                    .map(|arg| self.lower_expr(ctx, arg))
                    .collect::<Vec<_>>();
                return self.lower_list(ctx, elements, span);
            }
            // The functions `\==`, `\~==` and `\~=` name, which no call
            // of a name reaches: their operators' tests of two objects.
            "==" | "~==" | "~=" if args.len() == 2 => {
                let (lhs, rhs) = (Box::new(args[0].clone()), Box::new(args[1].clone()));
                let test = if callee == "~=" {
                    ast::Expr::Compare {
                        id,
                        op: ast::CompareOp::Eq,
                        lhs,
                        rhs,
                        span,
                    }
                } else {
                    ast::Expr::Identical { id, lhs, rhs, span }
                };
                let test = if callee == "==" {
                    test
                } else {
                    ast::negation(id, test, span)
                };
                return self.lower_expr(ctx, &test);
            }
            "values" | KERNEL_VALUES => {
                let mut values = args
                    .iter()
                    .map(|arg| self.lower_expr(ctx, arg))
                    .collect::<Vec<_>>();
                if let Some(expected) = expected_results
                    && expected.len() == values.len()
                {
                    adapt_literal_args(&mut values, expected.iter().map(Some));
                }
                let result_kinds = values
                    .iter()
                    .map(|value| self.expr_kind(value))
                    .collect::<Vec<_>>();
                return Expr::Values {
                    values,
                    result_kinds,
                    span,
                };
            }
            "signal" => {
                let [condition] = args else {
                    ctx.diagnostics.push(
                        Diagnostic::error(span, DiagnosticCode::AstInvalidSignal)
                            .with_arg(DiagnosticArg::unsigned("expected_count", 1))
                            .with_arg(DiagnosticArg::unsigned(
                                "actual_count",
                                u64::try_from(args.len()).unwrap_or(u64::MAX),
                            )),
                    );
                    return Expr::Error { span };
                };
                return self.lower_signal(ctx, condition, expected_results, span);
            }
            "error" => return self.lower_error(ctx, id, args, expected_results, span),
            "as" => return self.lower_as_call(ctx, args, span),
            "instance?" => {
                if let [value, target] = args
                    && let Some(target) = self.written_type(ctx, target)
                {
                    return self.lower_instance_of(ctx, value, &target, span);
                }
                // A type the program computes, such as a `<type-error>`'s
                // expected type, is tested by the intrinsic below.
            }
            _ => {}
        }
        let lowered_args: Vec<_> = args.iter().map(|arg| self.lower_expr(ctx, arg)).collect();
        if let Some(symbol) = self.library_function(callee) {
            return self.lower_function_call(ctx, &symbol, lowered_args, callee, span);
        }
        if callee == "concatenate" {
            return self.lower_concatenate(ctx, lowered_args, span);
        }
        // A built-in with several overloads sends to its generic when no
        // overload takes the arguments' types: an `<object>` among them, or
        // a class a program's method joined the generic for.
        if self.sends_to_built_in_generic(callee, &lowered_args)
            && let Some(generic) = self.built_in_generic_named(callee)
            && let Some(symbol) = self
                .generic_symbols
                .iter()
                .find(|symbol| symbol.id == generic)
                .cloned()
        {
            return self.lower_generic_send(ctx, &symbol, lowered_args, callee, span);
        }
        if callee == "class-of" {
            if lowered_args.len() != 1 {
                ctx.diagnostics
                    .push(Self::arity_mismatch(callee, 1, args.len(), span));
                return Expr::Error { span };
            }
            let object = lowered_args.into_iter().next().expect("arity was checked");
            return self.lower_class_of(ctx, object, span);
        }
        if let Some(call) = self.lower_intrinsic_call(ctx, callee, &lowered_args, span) {
            return call;
        }
        // Rounding an integer leaves it as it is.
        if matches!(callee, "floor" | "ceiling" | "round" | "truncate")
            && let [value] = lowered_args.as_slice()
            && matches!(
                self.expr_kind(value),
                ValueKind::I64 | ValueKind::I32 | ValueKind::U32
            )
        {
            return lowered_args
                .into_iter()
                .next()
                .expect("one argument was matched");
        }
        if let Some(builtin) = FloatBuiltin::from_name(callee) {
            return self.lower_float_call(ctx, builtin, lowered_args, span);
        }
        if let Some(functions) = text_functions_for_name(callee) {
            return self.lower_text_call(ctx, callee, functions, lowered_args, span);
        }
        if callee == ast::POSITION_FROM_OFFSET {
            return self.lower_text_call(
                ctx,
                callee,
                &[TextFunction::PositionFromOffset],
                lowered_args,
                span,
            );
        }
        if let Some(op) = BinaryOp::bitwise_function(callee) {
            return self.lower_bitwise(ctx, op, lowered_args, span);
        }
        ctx.diagnostics.push(
            Diagnostic::error(span, DiagnosticCode::UnresolvedFunctionOrGeneric)
                .with_arg(DiagnosticArg::text("callee", callee)),
        );
        Expr::Error { span }
    }

    pub(super) fn lower_intrinsic_call(
        &self,
        ctx: &mut FunctionContext,
        callee: &str,
        args: &[Expr],
        span: Span,
    ) -> Option<Expr> {
        let intrinsic = intrinsic_for_name(callee)?;
        let expected = intrinsic_arity(intrinsic);
        if args.len() != expected {
            ctx.diagnostics
                .push(Self::arity_mismatch(callee, expected, args.len(), span));
            return Some(Expr::Error { span });
        }
        let mut args = args.to_vec();
        // A list operation checks an `<object>` argument where it takes a
        // `<list>` or a `<pair>`, as a declaration would.
        if matches!(
            intrinsic,
            Intrinsic::ListHead
                | Intrinsic::ListTail
                | Intrinsic::ListHeadSetter
                | Intrinsic::ListTailSetter
        ) {
            let (index, class) = match intrinsic {
                Intrinsic::ListHead | Intrinsic::ListTail => (0, BuiltinValueClass::List),
                _ => (1, BuiltinValueClass::Pair),
            };
            let class = self.builtin_value_class(class)?;
            let arg = core::mem::replace(&mut args[index], Expr::Error { span });
            args[index] = self.narrow(arg, ValueKind::Object(class), None);
        }
        // `concatenate` takes characters too, each as a one-character
        // string.
        if intrinsic == Intrinsic::Concatenate {
            let string = self.builtin_value_class(BuiltinValueClass::String)?;
            for arg in &mut args {
                if self.expr_kind(arg) == ValueKind::Char {
                    let span = arg.span();
                    let character = core::mem::replace(arg, Expr::Error { span });
                    *arg = Expr::IntrinsicCall {
                        intrinsic: Intrinsic::Text(TextFunction::CharacterToString),
                        args: vec![character],
                        result_kind: ValueKind::String(string),
                        span,
                    };
                }
            }
        }
        Some(self.checked_intrinsic_call(ctx, intrinsic, callee, args, span))
    }

    /// Whether a module-level definition of `name` (a function, a host
    /// function, or a generic of its own) replaces the built-in collection
    /// generic of that name.
    pub(super) fn shadows_collection_generic(&self, name: &str) -> bool {
        self.resolve_function(name).is_some()
            || self.resolve_host_function(name).is_some()
            || self.resolve_generic(name).is_some_and(|symbol| {
                !self.is_kernel_generic(symbol.id) && !self.is_slot_getter_generic(symbol.id)
            })
    }

    /// Whether `generic` is one the compiler made for slots' getters,
    /// rather than the program's own: it serves its slots' classes and
    /// takes no name from a built-in.
    pub(super) fn is_slot_getter_generic(&self, generic: GenericFunctionId) -> bool {
        self.generics
            .get(generic.0 as usize)
            .is_some_and(|generic| {
                matches!(generic.origin, GenericFunctionOrigin::SlotGetter { .. })
            })
    }

    /// Whether `generic` is one of the kernel's open generics a program's
    /// methods join: a built-in collection generic, or the built-in generic
    /// a built-in function with several overloads is.
    pub(super) fn is_kernel_generic(&self, generic: GenericFunctionId) -> bool {
        self.collection_generics
            .iter()
            .any(|(_, id)| *id == generic)
            || self.built_in_generics.iter().any(|(_, id)| *id == generic)
    }

    /// The value the built-in `name` is, creating it on first use: its
    /// hidden kernel function when it has one overload, its built-in
    /// generic when it has several (see the `built_in` module). `None`
    /// when `name` is no built-in with a value.
    pub(super) fn built_in_value(&mut self, name: &str) -> Option<KnownCallable> {
        if self.program_defines(name) {
            return None;
        }
        if let Some(symbol) = self.library_function(name) {
            return Some(KnownCallable::DirectFunction(symbol.id));
        }
        let overloads = built_in::overloads(name)?;
        Some(match overloads.as_slice() {
            [params] => KnownCallable::DirectFunction(self.built_in_function(name, params)),
            _ => KnownCallable::GenericFunction(self.built_in_generic(name, &overloads)),
        })
    }

    /// The built-in generic named `name`, creating it on first use, when
    /// `name` is a built-in with several overloads that no definition of
    /// the program takes.
    pub(super) fn built_in_generic_named(&mut self, name: &str) -> Option<GenericFunctionId> {
        if self.program_defines(name) {
            return None;
        }
        let overloads = built_in::overloads(name).filter(|overloads| overloads.len() > 1)?;
        Some(self.built_in_generic(name, &overloads))
    }

    /// Whether a call of the built-in `name` with `args` sends to its
    /// built-in generic: it has several overloads, none takes the
    /// arguments' types as typing sees them, and one of those types may
    /// have a method all the same, an `<object>` or a class of the
    /// program's own, whose methods may join the generic. A call of a
    /// built-in with one overload, or of kernel types none takes, lowers
    /// the built-in's call, inline or reported.
    pub(super) fn sends_to_built_in_generic(&mut self, name: &str, args: &[Expr]) -> bool {
        let Some(overloads) = built_in::overloads(name).filter(|overloads| overloads.len() > 1)
        else {
            return false;
        };
        let actual = args
            .iter()
            .map(|arg| self.expr_kind(arg))
            .collect::<Vec<_>>();
        let may_join = actual.iter().any(|kind| match kind {
            ValueKind::Any => true,
            ValueKind::Object(class) => self.classes.get(class.0 as usize).is_some_and(|class| {
                matches!(
                    class.origin,
                    ClassOrigin::Native | ClassOrigin::HostBacked { .. }
                )
            }),
            _ => false,
        });
        may_join
            && !overloads.iter().any(|params| {
                params.len() == actual.len()
                    && params.iter().zip(&actual).all(|(param, actual)| {
                        let expected = self.resolve_type_name(param, false, Span::default());
                        *actual == ValueKind::Error || self.kinds_match(expected, *actual)
                    })
            })
    }

    /// The hidden kernel function the single-overload built-in `name`,
    /// taking `params`, is as a value, creating it on first use. Its body
    /// is the built-in's call of its parameters, lowered as any call of the
    /// built-in is, and its contract is closed: its results are the
    /// call's.
    pub(super) fn built_in_function(&mut self, name: &str, params: &[&str]) -> FunctionId {
        if let Some((_, function)) = self
            .built_in_functions
            .iter()
            .find(|(existing, _)| existing == name)
        {
            return function.id;
        }
        let id = FunctionId(u32::try_from(self.functions.len()).unwrap_or(u32::MAX));
        let definition = DefinitionId::new(
            self.source_file,
            DefinitionKind::Function,
            name,
            BUILT_IN_DISCRIMINATOR,
        );
        let (ctx, locals, param_kinds, body) = self.built_in_body(name, definition, params);
        let result_kinds = self.expr_kinds(&body.result);
        let result_callable_sigs = self.expr_result_callable_signatures(&body.result);
        let arity = param_kinds.len();
        self.functions.push(FunctionSymbol {
            name: name.into(),
            id,
            param_kinds: param_kinds.clone(),
            rest: false,
            param_callable_sigs: vec![None; arity],
            param_ranges: vec![None; arity],
            return_kinds: result_kinds.clone(),
            return_callable_sigs: result_callable_sigs.clone(),
            return_ranges: vec![None; result_kinds.len()],
            return_annotation: Some(result_kinds.clone()),
            span: Span::default(),
        });
        self.built_in_functions.push((
            name.into(),
            Function {
                id,
                definition,
                name: name.into(),
                params: locals,
                param_kinds,
                param_callable_sigs: vec![None; arity],
                param_ranges: vec![None; arity],
                locals: ctx.locals,
                body,
                result_ranges: vec![None; result_kinds.len()],
                result_kinds: result_kinds.clone(),
                result_callable_sigs,
                return_annotation: Some(result_kinds),
                entry_checks: Vec::new(),
                keywords: Vec::new(),
                rest: false,
                strict: false,
                kernel: true,
                span: Span::default(),
            },
        ));
        id
    }

    /// The built-in generic the built-in `name` with several overloads,
    /// `overloads`, is, creating it on first use. Its parameters are
    /// unannotated, as a numeric generic's are, and each result is the
    /// overloads' own where they agree and an `<object>` where they do not.
    /// It persists across lowering passes; its kernel methods are
    /// regenerated with every pass ([`Self::collect_built_in_methods`]).
    pub(super) fn built_in_generic(
        &mut self,
        name: &str,
        overloads: &[Vec<&'static str>],
    ) -> GenericFunctionId {
        if let Some((_, id)) = self
            .built_in_generics
            .iter()
            .find(|(existing, _)| existing == name)
        {
            return *id;
        }
        let id = GenericFunctionId(u32::try_from(self.generics.len()).unwrap_or(u32::MAX));
        let definition = DefinitionId::new(
            self.source_file,
            DefinitionKind::Generic,
            name,
            BUILT_IN_DISCRIMINATOR,
        );
        let mut result_kinds: Option<Vec<ValueKind>> = None;
        for params in overloads {
            let (_, _, _, body) = self.built_in_body(name, definition, params);
            let kinds = self.expr_kinds(&body.result);
            result_kinds = Some(match result_kinds {
                None => kinds,
                Some(joined) => joined
                    .into_iter()
                    .zip(kinds)
                    .map(|(joined, kind)| if joined == kind { kind } else { ValueKind::Any })
                    .collect(),
            });
        }
        let result_kinds = result_kinds.unwrap_or_default();
        let arity = overloads.first().map_or(0, Vec::len);
        let results = result_kinds.len();
        self.generic_symbols.push(GenericSymbol {
            name: name.into(),
            id,
            param_kinds: vec![None; arity],
            param_ranges: vec![None; arity],
            return_kinds: result_kinds.clone(),
            return_callable_sigs: vec![None; results],
            return_ranges: vec![None; results],
            return_annotation: Some(result_kinds.clone()),
            dispatch_param: 0,
            span: Span::default(),
        });
        self.generics.push(GenericFunction {
            id,
            definition,
            name: name.into(),
            params: BUILT_IN_PARAMS
                .iter()
                .take(arity)
                .map(|name| (*name).into())
                .collect(),
            param_kinds: vec![None; arity],
            param_ranges: vec![None; arity],
            arity,
            dispatch_param: 0,
            dispatch_params: (0..arity).collect(),
            result_kinds: result_kinds.clone(),
            result_callable_sigs: vec![None; results],
            result_ranges: vec![None; results],
            return_annotation: Some(result_kinds),
            span: Span::default(),
            origin: GenericFunctionOrigin::BuiltIn { generic: id },
            sealing: Sealing::Open,
            strict: false,
            keywords: Vec::new(),
        });
        self.built_in_generics.push((name.into(), id));
        id
    }

    /// Generates the kernel methods of every built-in generic created so
    /// far, one per overload of its built-in: the built-in's call of the
    /// method's parameters, each of its overload's type.
    pub(super) fn collect_built_in_methods(&mut self) {
        for (name, generic) in self.built_in_generics.clone() {
            for params in built_in::overloads(&name).unwrap_or_default() {
                let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
                let definition = DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Method,
                    &name,
                    &format!("{BUILT_IN_DISCRIMINATOR}:{}", params.join(",")),
                );
                let (ctx, locals, kinds, body) = self.built_in_body(&name, definition, &params);
                let specializers = kinds
                    .iter()
                    .map(|kind| self.method_specializer_for_kind(*kind))
                    .collect::<Vec<_>>();
                let result_kinds = self.expr_kinds(&body.result);
                self.methods.push(Method {
                    id,
                    definition,
                    generic,
                    specializer: specializers
                        .first()
                        .copied()
                        .flatten()
                        .unwrap_or(OBJECT_CLASS_ID),
                    specializers,
                    param: locals.first().copied().unwrap_or(LocalId(u32::MAX)),
                    params: locals,
                    locals: ctx.locals,
                    body,
                    result_ranges: vec![None; result_kinds.len()],
                    result_kinds: result_kinds.clone(),
                    return_annotation: Some(result_kinds),
                    span: Span::default(),
                    origin: MethodOrigin::BuiltIn,
                    strict: false,
                });
            }
        }
    }

    /// A built-in's call of parameters of the types `params`, of the
    /// function or method `definition`: the context holding them, their
    /// locals and kinds, and the body, the call lowered as a call of the
    /// built-in always is.
    pub(super) fn built_in_body(
        &mut self,
        name: &str,
        definition: DefinitionId,
        params: &[&str],
    ) -> (FunctionContext, Vec<LocalId>, Vec<ValueKind>, Block) {
        let span = Span::default();
        let mut ctx = FunctionContext::new();
        let mut locals = Vec::new();
        let mut kinds = Vec::new();
        let mut args = Vec::new();
        let id = AstNodeId::generated(self.source_file, BUILT_IN_TAG, name, 0, 0);
        debug_assert!(
            params.len() <= BUILT_IN_PARAMS.len(),
            "a built-in takes at most as many parameters as have names"
        );
        for (param, type_name) in BUILT_IN_PARAMS.iter().zip(params) {
            let kind = self.resolve_type_name(type_name, false, span);
            locals.push(ctx.add_local(
                self.local_definition(definition, param),
                (*param).into(),
                kind,
                None,
                span,
            ));
            kinds.push(kind);
            args.push(ast::Expr::Name {
                id,
                name: (*param).into(),
                span,
            });
        }
        let result = self.lower_built_in_call(&mut ctx, id, name, &args, &[], None, span);
        self.diagnostics.append(&mut ctx.diagnostics);
        let body = Block {
            statements: Vec::new(),
            result,
            span,
        };
        (ctx, locals, kinds, body)
    }

    /// The kernel library, parsed on first use.
    pub(super) fn library(&mut self) -> &library::Library {
        self.library.get_or_insert_with(library::Library::parse)
    }

    /// The symbol of the kernel library's function `name`, creating it on
    /// first use: one the library exports, or in the library's own code
    /// any of its functions. Its body is lowered with the pass's others
    /// ([`Self::lower_library_functions`]).
    pub(super) fn library_function(&mut self, name: &str) -> Option<FunctionSymbol> {
        if !self.kernel_scope && !library::exports(name) {
            return None;
        }
        self.kernel_library_function(name)
    }

    /// The symbol of the kernel library's function `name`, exported or
    /// not, for code the compiler writes; see [`Self::library_function`].
    pub(super) fn kernel_library_function(&mut self, name: &str) -> Option<FunctionSymbol> {
        if let Some((_, id)) = self
            .library_functions
            .iter()
            .find(|(existing, _)| existing == name)
        {
            return self.functions.get(id.0 as usize).cloned();
        }
        let function = self.library().function(name)?.clone();
        let id = FunctionId(u32::try_from(self.functions.len()).unwrap_or(u32::MAX));
        let scope = core::mem::replace(&mut self.kernel_scope, true);
        let symbol = self.function_symbol(id, &function);
        self.kernel_scope = scope;
        self.functions.push(symbol.clone());
        self.library_functions.push((name.into(), id));
        Some(symbol)
    }

    /// Lowers the body of every kernel library function created so far,
    /// and of any those bodies name in turn, in the kernel's scope.
    pub(super) fn lower_library_functions(&mut self) {
        let scope = core::mem::replace(&mut self.kernel_scope, true);
        let mut index = 0;
        while let Some((name, id)) = self.library_functions.get(index).cloned() {
            let Some(function) = self.library().function(&name).cloned() else {
                index += 1;
                continue;
            };
            let mut lowered = self.lower_function(id, &function);
            lowered.kernel = true;
            lowered.keywords = Vec::new();
            if let Some(body) = self.library_bodies.get_mut(index) {
                *body = lowered;
            } else {
                self.library_bodies.push(lowered);
            }
            index += 1;
        }
        self.kernel_scope = scope;
    }

    /// Generates the kernel library's methods of the collection generic
    /// `function`, `generic`, each lowered in the kernel's scope as a kernel
    /// method of the generic.
    pub(super) fn collect_library_methods(
        &mut self,
        function: CollectionFunction,
        generic: GenericFunctionId,
    ) {
        let methods = self
            .library()
            .methods(function.name())
            .cloned()
            .collect::<Vec<_>>();
        let scope = core::mem::replace(&mut self.kernel_scope, true);
        for method in methods {
            let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
            let mut ctx = FunctionContext::new();
            ctx.shared_names = ast::shared_local_names(&method.body);
            let mut params = Vec::new();
            let mut specializers = Vec::new();
            for param in &method.params {
                let class = match &param.specializer {
                    Some(ast::TypeExpr::Named { name, .. }) => self
                        .resolve_class(name)
                        .map_or(OBJECT_CLASS_ID, |class| class.id),
                    _ => OBJECT_CLASS_ID,
                };
                let kind = if class == OBJECT_CLASS_ID {
                    ValueKind::Any
                } else {
                    self.kind_for_builtin_class(class)
                        .unwrap_or(ValueKind::Object(class))
                };
                let local = ctx.add_local(
                    self.local_definition(method.definition, &param.name),
                    param.name.clone(),
                    kind,
                    None,
                    Span::default(),
                );
                ctx.allow_assignment(local);
                params.push(local);
                specializers.push(Some(class));
            }
            // The generic's keywords follow its required parameters.
            for keyword in function.keywords() {
                let local = ctx.add_local(
                    self.local_definition(method.definition, keyword),
                    (*keyword).into(),
                    ValueKind::Any,
                    None,
                    Span::default(),
                );
                params.push(local);
                specializers.push(Some(OBJECT_CLASS_ID));
            }
            let (result_kinds, result_sigs) = self.collection_results(function);
            let mut body =
                self.lower_result_block(&mut ctx, &method.body, Some(&result_kinds), &result_sigs);
            let result = core::mem::replace(&mut body.result, Expr::Error { span: body.span });
            body.result = self.narrow_results(
                &mut ctx,
                result,
                &result_kinds,
                &result_sigs,
                "function-result",
            );
            self.diagnostics.append(&mut ctx.diagnostics);
            self.methods.push(Method {
                id,
                definition: method.definition,
                generic,
                specializer: specializers
                    .get(function.collection_index())
                    .copied()
                    .flatten()
                    .unwrap_or(OBJECT_CLASS_ID),
                specializers,
                param: params
                    .get(function.collection_index())
                    .copied()
                    .unwrap_or(LocalId(u32::MAX)),
                params,
                locals: ctx.locals,
                body,
                result_ranges: vec![None; result_kinds.len()],
                result_kinds: result_kinds.clone(),
                return_annotation: Some(result_kinds),
                span: Span::default(),
                origin: MethodOrigin::Collection { function },
                strict: false,
            });
        }
        self.kernel_scope = scope;
    }

    /// Returns the built-in collection generic named `name`, creating it on
    /// first use, unless the module defines `name` itself.
    pub(super) fn collection_generic_named(&mut self, name: &str) -> Option<GenericFunctionId> {
        let function = CollectionFunction::from_name(name)?;
        if self.shadows_collection_generic(name) {
            return None;
        }
        Some(self.collection_generic(function))
    }

    /// Returns the built-in generic for `function`, creating it on first
    /// use. It persists across lowering passes; its kernel methods are
    /// regenerated with every pass ([`Self::collect_collection_methods`]).
    pub(super) fn collection_generic(&mut self, function: CollectionFunction) -> GenericFunctionId {
        if let Some((_, id)) = self
            .collection_generics
            .iter()
            .find(|(existing, _)| *existing == function)
        {
            return *id;
        }
        let id = GenericFunctionId(u32::try_from(self.generics.len()).unwrap_or(u32::MAX));
        let name = function.name();
        let required = function.arity();
        let arity = required + function.keywords().len();
        // Keyword parameters are `<object>`s, after the required ones.
        let param_kinds = (0..arity)
            .map(|index| (index >= required).then_some(ValueKind::Any))
            .collect::<Vec<_>>();
        let (result_kinds, result_sigs) = self.collection_results(function);
        self.generic_symbols.push(GenericSymbol {
            name: name.into(),
            id,
            param_kinds: param_kinds.clone(),
            param_ranges: vec![None; arity],
            return_kinds: result_kinds.clone(),
            return_callable_sigs: result_sigs.clone(),
            return_ranges: vec![None; result_kinds.len()],
            return_annotation: Some(result_kinds.clone()),
            dispatch_param: function.collection_index(),
            span: Span::default(),
        });
        self.generics.push(GenericFunction {
            id,
            definition: DefinitionId::new(
                self.source_file,
                DefinitionKind::Generic,
                name,
                "collection",
            ),
            name: name.into(),
            params: function
                .params()
                .iter()
                .chain(function.keywords())
                .map(|name| (*name).into())
                .collect(),
            param_kinds,
            param_ranges: vec![None; arity],
            arity,
            dispatch_param: function.collection_index(),
            dispatch_params: (0..required).collect(),
            result_ranges: vec![None; result_kinds.len()],
            result_kinds: result_kinds.clone(),
            result_callable_sigs: result_sigs,
            return_annotation: Some(result_kinds),
            span: Span::default(),
            origin: GenericFunctionOrigin::Collection { function },
            sealing: Sealing::Open,
            strict: false,
            keywords: function
                .keywords()
                .iter()
                .map(|name| KeywordParam {
                    name: (*name).into(),
                    default: None,
                })
                .collect(),
        });
        self.collection_generics.push((function, id));
        id
    }

    /// The results a collection generic declares, with their callable
    /// signatures: `forward-iteration-protocol`'s seven, whose callables
    /// take and return `<object>`s (`finished-state?` a `<boolean>`).
    pub(super) fn collection_results(
        &self,
        function: CollectionFunction,
    ) -> (Vec<ValueKind>, Vec<Option<CallableSignature>>) {
        let kind = match function {
            CollectionFunction::Size => ValueKind::I64,
            CollectionFunction::Element
            | CollectionFunction::ElementSetter
            | CollectionFunction::Add => ValueKind::Any,
            CollectionFunction::ForwardIterationProtocol => {
                let callable = |params: usize, result: ValueKind| {
                    Some(CallableSignature::flat(
                        vec![ValueKind::Any; params],
                        vec![result],
                    ))
                };
                let sigs = vec![
                    None,
                    None,
                    callable(2, ValueKind::Any),
                    callable(3, ValueKind::Bool),
                    callable(2, ValueKind::Any),
                    callable(2, ValueKind::Any),
                    None,
                ];
                let kinds = sigs
                    .iter()
                    .map(|sig| {
                        if sig.is_some() {
                            ValueKind::Callable
                        } else {
                            ValueKind::Any
                        }
                    })
                    .collect();
                return (kinds, sigs);
            }
        };
        (vec![kind], vec![None])
    }

    /// Generates the kernel methods of `forward-iteration-protocol`, one per
    /// class in [`iteration::ITERATION_CLASSES`], by lowering the syntax
    /// trees [`iteration::KernelTree`] writes for them.
    pub(super) fn collect_iteration_methods(&mut self, generic: GenericFunctionId) {
        let function = CollectionFunction::ForwardIterationProtocol;
        for class_kind in iteration::ITERATION_CLASSES {
            let Some(class) = self.builtin_value_class(*class_kind) else {
                continue;
            };
            let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Method,
                function.name(),
                &format!("collection:{}", class_kind.name()),
            );
            let kind = self
                .kind_for_builtin_class(class)
                .unwrap_or(ValueKind::Object(class));
            let mut ctx = FunctionContext::new();
            let param = ctx.add_local(
                self.local_definition(definition, "c"),
                "c".into(),
                kind,
                None,
                Span::default(),
            );
            let tree = iteration::KernelTree::new(self.source_file, class_kind.name())
                .protocol_body(*class_kind, definition);
            let body = self.lower_block(&mut ctx, &tree, None);
            self.diagnostics.append(&mut ctx.diagnostics);
            let (result_kinds, _) = self.collection_results(function);
            self.methods.push(Method {
                id,
                definition,
                generic,
                specializer: class,
                specializers: vec![Some(class)],
                param,
                params: vec![param],
                locals: ctx.locals,
                body,
                result_ranges: vec![None; result_kinds.len()],
                result_kinds: result_kinds.clone(),
                return_annotation: Some(result_kinds),
                span: Span::default(),
                origin: MethodOrigin::Collection { function },
                strict: false,
            });
        }
    }

    /// Generates the kernel methods of every collection generic created so
    /// far, from [`BUILTIN_METHODS`]: each runs its row's operation on its
    /// parameters.
    pub(super) fn collect_collection_methods(&mut self) {
        for (function, generic) in self.collection_generics.clone() {
            self.collect_library_methods(function, generic);
            if function == CollectionFunction::ForwardIterationProtocol {
                self.collect_iteration_methods(generic);
                continue;
            }
            for builtin in collection::builtin_methods(function) {
                let classes = function
                    .params()
                    .iter()
                    .chain(function.keywords())
                    .enumerate()
                    .map(|(index, _)| {
                        if index == function.collection_index() {
                            self.builtin_value_class(builtin.collection)
                        } else if index == function.collection_index() + 1 {
                            match builtin.key {
                                Some(collection::MethodKey::Class(key)) => {
                                    self.builtin_value_class(key)
                                }
                                Some(collection::MethodKey::Object) => Some(OBJECT_CLASS_ID),
                                None => None,
                            }
                        } else {
                            Some(OBJECT_CLASS_ID)
                        }
                    })
                    .collect::<Option<Vec<_>>>();
                let Some(classes) = classes else {
                    continue;
                };
                let collection = self.builtin_value_class(builtin.collection);
                let id = MethodId(u32::try_from(self.methods.len()).unwrap_or(u32::MAX));
                let definition = DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Method,
                    function.name(),
                    &format!("collection:{}", builtin.collection.name()),
                );
                let mut ctx = FunctionContext::new();
                let mut params = Vec::new();
                let mut args = Vec::new();
                for (name, class) in function
                    .params()
                    .iter()
                    .chain(function.keywords())
                    .zip(&classes)
                {
                    let kind = self
                        .kind_for_builtin_class(*class)
                        .unwrap_or(ValueKind::Any);
                    let local = ctx.add_local(
                        self.local_definition(definition, name),
                        (*name).into(),
                        kind,
                        None,
                        Span::default(),
                    );
                    params.push(local);
                    args.push(Expr::Local {
                        local,
                        result_kind: kind,
                        callable_signature: None,
                        span: Span::default(),
                    });
                }
                let result = self.kernel_method_body(&mut ctx, function, builtin, args);
                let result_kinds = vec![self.expr_kind(&result)];
                self.methods.push(Method {
                    id,
                    definition,
                    generic,
                    specializer: collection.unwrap_or(OBJECT_CLASS_ID),
                    specializers: classes.into_iter().map(Some).collect(),
                    param: params
                        .get(function.collection_index())
                        .copied()
                        .unwrap_or(LocalId(u32::MAX)),
                    params,
                    locals: ctx.locals,
                    body: Block {
                        statements: Vec::new(),
                        result,
                        span: Span::default(),
                    },
                    result_ranges: vec![None; result_kinds.len()],
                    result_kinds: result_kinds.clone(),
                    return_annotation: Some(result_kinds),
                    span: Span::default(),
                    origin: MethodOrigin::Collection { function },
                    strict: false,
                });
            }
        }
    }

    /// The body of `builtin`, a kernel method of `function`, over `args`,
    /// its parameters read: its operation on them. A generic's keywords
    /// follow its required parameters, and a kernel method that takes one,
    /// `element`'s `default`, runs its operation on the required ones when
    /// the call passed `$unsupplied` for it, and otherwise its defaulting
    /// operation, the default checked to be what that takes.
    pub(super) fn kernel_method_body(
        &mut self,
        ctx: &mut FunctionContext,
        function: CollectionFunction,
        builtin: &BuiltinMethod,
        mut args: Vec<Expr>,
    ) -> Expr {
        let span = Span::default();
        let call = |this: &Self, intrinsic: Intrinsic, args: Vec<Expr>| Expr::IntrinsicCall {
            intrinsic,
            args,
            result_kind: this.intrinsic_result_kind(intrinsic),
            span,
        };
        let keyword_args = args.split_off(function.arity().min(args.len()));
        let (Some(default), Some(with_default)) = (keyword_args.first(), builtin.with_default)
        else {
            return call(self, builtin.operation, args);
        };
        // A string's `default:` may be any object, as Dylan's is: the
        // kernel method answers it at or past the end, and the character
        // at the position otherwise.
        if with_default == Intrinsic::Text(TextFunction::StringElementOr)
            && let [string, key] = args.as_slice()
        {
            let span = Span::default();
            let end = Expr::IntrinsicCall {
                intrinsic: Intrinsic::Text(TextFunction::EndPosition),
                args: vec![string.clone()],
                result_kind: ValueKind::Position,
                span,
            };
            let past_end = Expr::IntrinsicCall {
                intrinsic: Intrinsic::PositionCompare(CompareOp::Ge),
                args: vec![key.clone(), end],
                result_kind: ValueKind::Bool,
                span,
            };
            let character = || Expr::Cast {
                site: SiteId::PENDING,
                value: Box::new(call(self, builtin.operation, args.clone())),
                class: OBJECT_CLASS_ID,
                explicit: false,
                span,
            };
            let defaulted = Expr::If {
                condition: Box::new(past_end),
                refinement: None,
                then_branch: Box::new(default.clone()),
                else_branch: Box::new(character()),
                span,
            };
            return Expr::If {
                condition: Box::new(Expr::Identical {
                    lhs: Box::new(default.clone()),
                    rhs: Box::new(self.unsupplied(span)),
                    span,
                }),
                refinement: None,
                then_branch: Box::new(character()),
                else_branch: Box::new(defaulted),
                span,
            };
        }
        let index = args.len();
        let default_arg = if self.intrinsic_arg_matches(with_default, index, ValueKind::Any) {
            default.clone()
        } else {
            // A default of a kernel class, as a string's `<character>` is.
            let class = BuiltinValueClass::ALL
                .iter()
                .filter_map(|(kind, _)| self.builtin_value_class(*kind))
                .find(|class| {
                    self.kind_for_builtin_class(*class)
                        .is_some_and(|kind| self.intrinsic_arg_matches(with_default, index, kind))
                });
            match class {
                Some(class) => self.cast_to_class(ctx, default.clone(), class, span),
                None => return call(self, builtin.operation, args),
            }
        };
        let plain = call(self, builtin.operation, args.clone());
        let mut defaulted_args = args;
        defaulted_args.push(default_arg);
        let defaulted = call(self, with_default, defaulted_args);
        let unsupplied = self.unsupplied(span);
        Expr::If {
            condition: Box::new(Expr::Identical {
                lhs: Box::new(default.clone()),
                rhs: Box::new(unsupplied),
                span,
            }),
            refinement: None,
            then_branch: Box::new(plain),
            else_branch: Box::new(defaulted),
            span,
        }
    }

    /// Whether the class of a value of kind `kind` has a slot getter named
    /// `name`, itself or through a superclass.
    pub(super) fn class_has_accessor(&self, kind: ValueKind, name: &str) -> bool {
        let ValueKind::Object(mut class) = kind else {
            return false;
        };
        loop {
            let Some(info) = self.classes.get(class.0 as usize) else {
                return false;
            };
            if info
                .direct_slots
                .iter()
                .any(|slot| slot.accessor.name == name)
            {
                return true;
            }
            let Some(superclass) = info.superclass else {
                return false;
            };
            class = superclass;
        }
    }

    /// Lowers a call of a built-in collection generic: a send passing every
    /// keyword, `$unsupplied` for each the call does not pass, or the kernel
    /// method's operation itself when typing's view of the receiver already
    /// fixes the method.
    pub(super) fn lower_collection_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        function: CollectionFunction,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        let name = function.name();
        let args = args
            .iter()
            .map(|arg| self.lower_expr(ctx, arg))
            .collect::<Vec<_>>();
        // A slot getter of the same name serves its own class.
        if let [receiver] = args.as_slice()
            && keywords.is_empty()
            && self.class_has_accessor(self.expr_kind(receiver), name)
        {
            let receiver = args.into_iter().next().expect("one argument was matched");
            return self.lower_accessor_call(ctx, receiver, name, span);
        }
        let generic = self.collection_generic(function);
        let Some(symbol) = self
            .generic_symbols
            .iter()
            .find(|symbol| symbol.id == generic)
            .cloned()
        else {
            return Expr::Error { span };
        };
        let signature = keywords::kernel_signature(function);
        let scope = ctx.scope_start();
        let lowered = self.lower_keyword_args(
            ctx,
            id,
            name,
            &signature,
            &symbol.param_kinds,
            &[],
            args,
            keywords,
            span,
        );
        ctx.hide_locals_from(scope);
        let Some((lets, mut args)) = lowered else {
            return Expr::Error { span };
        };
        // The keyword arguments, after the required ones: `default:`, when
        // the call passes it.
        let keyword_args = args.split_off(function.arity().min(args.len()));
        let default = keyword_args
            .first()
            .filter(|arg| !arg.is_unsupplied())
            .cloned();
        let first_diagnostic = ctx.diagnostics.len();
        if function == CollectionFunction::Element
            && let Some(default) = &default
            && let [string, key] = args.as_slice()
            && matches!(self.expr_kind(string), ValueKind::String(_))
            && self.expr_kind(key) == ValueKind::Position
            && !matches!(self.expr_kind(default), ValueKind::Char | ValueKind::Error)
        {
            let call = self.string_element_or_object(ctx, id, args, default.clone(), span);
            return with_lets(lets, call, span);
        }
        let call = match self.lower_kernel_collection_call(ctx, function, &args, default, span) {
            Some(call) => call,
            None => {
                args.extend(keyword_args);
                self.lower_generic_send(ctx, &symbol, args, name, span)
            }
        };
        name_keyword_mismatches(&mut ctx.diagnostics[first_diagnostic..], &signature);
        with_lets(lets, call, span)
    }

    /// `element(s, p, default: d)` of a string, for a default that is not a
    /// `<character>`, as Dylan's `default:` may be any object: `d` at or
    /// past the end of `s`, and otherwise the character at `p`, as an
    /// `<object>`. The string, the position and the default are each
    /// evaluated once, in order.
    pub(super) fn string_element_or_object(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        args: Vec<Expr>,
        default: Expr,
        span: Span,
    ) -> Expr {
        let scope = ctx.scope_start();
        let mut lets = Vec::new();
        let mut reads = Vec::new();
        for (role, value) in ["string", "key", "default"]
            .into_iter()
            .zip(args.into_iter().chain([default]))
        {
            let name = format!("element {role}@{}", span.start);
            let bound = self.bind_hidden_local(ctx, id, &name, value, span);
            let kind = ctx.local_kind(bound.local);
            reads.push(Expr::Local {
                local: bound.local,
                result_kind: kind,
                callable_signature: None,
                span,
            });
            lets.push(bound);
        }
        ctx.hide_locals_from(scope);
        let [string, key, default] = <[Expr; 3]>::try_from(reads).expect("three values were bound");
        let end = Expr::IntrinsicCall {
            intrinsic: Intrinsic::Text(TextFunction::EndPosition),
            args: vec![string.clone()],
            result_kind: ValueKind::Position,
            span,
        };
        let past_end = Expr::IntrinsicCall {
            intrinsic: Intrinsic::PositionCompare(CompareOp::Ge),
            args: vec![key.clone(), end],
            result_kind: ValueKind::Bool,
            span,
        };
        let character = self.checked_intrinsic_call(
            ctx,
            Intrinsic::Text(TextFunction::StringElement),
            "element",
            vec![string, key],
            span,
        );
        let call = Expr::If {
            condition: Box::new(past_end),
            refinement: None,
            then_branch: Box::new(default),
            else_branch: Box::new(Expr::Cast {
                site: SiteId::PENDING,
                value: Box::new(character),
                class: OBJECT_CLASS_ID,
                explicit: false,
                span,
            }),
            span,
        };
        with_lets(lets, call, span)
    }

    /// The kernel method's operation of a call of `function` with the
    /// required `args`, passing `default:` when given, where the receiver's
    /// type fixes the method: a text receiver, whose class is closed and
    /// over which the generic is sealed, so that its precise result, a
    /// `<character>` for `element`, is kept; or a receiver of a kernel class
    /// with a defaulting operation, for a call passing `default:`. Returns
    /// `None` for a send.
    pub(super) fn lower_kernel_collection_call(
        &self,
        ctx: &mut FunctionContext,
        function: CollectionFunction,
        args: &[Expr],
        default: Option<Expr>,
        span: Span,
    ) -> Option<Expr> {
        let name = function.name();
        if args.len() != function.arity() {
            return None;
        }
        // A generic whose rows also differ by key, as `add!`'s builder rows
        // do by element, takes the one row the key's class picks.
        let key_class = args
            .get(function.collection_index() + 1)
            .and_then(|key| self.value_kind_class(self.expr_kind(key)));
        let text_method = self
            .value_kind_class(self.expr_kind(&args[function.collection_index()]))
            .and_then(|class| {
                let mut rows = collection::builtin_methods(function).filter(|method| {
                    matches!(method.operation, Intrinsic::Text(_))
                        && self.builtin_value_class(method.collection) == Some(class)
                        && match method.key {
                            Some(collection::MethodKey::Class(key))
                                if function == CollectionFunction::Add =>
                            {
                                key_class.is_some_and(|actual| {
                                    self.builtin_value_class(key) == Some(actual)
                                })
                            }
                            _ => true,
                        }
                });
                let row = rows.next()?;
                rows.next().is_none().then_some(row)
            });
        // A key typing does not know is a position, an `<object>`,
        // dispatches instead.
        if let Some(method) = text_method {
            let mut direct = args.to_vec();
            let operation = match &default {
                Some(default) => {
                    direct.push(default.clone());
                    method.with_default.unwrap_or(method.operation)
                }
                None => method.operation,
            };
            // Only an `<object>` argument may still be of the method's type.
            let may_dispatch = direct.iter().enumerate().any(|(index, arg)| {
                let kind = self.expr_kind(arg);
                kind == ValueKind::Any && !self.intrinsic_arg_matches(operation, index, kind)
            });
            if !may_dispatch || default.is_some() {
                return Some(self.checked_intrinsic_call(ctx, operation, name, direct, span));
            }
        }
        // A receiver of a kernel class with a defaulting operation runs it
        // for a call passing `default:`; any other call sends, and the
        // kernel method tests for `$unsupplied` itself.
        let default = default?;
        let collection = self.expr_kind(&args[function.collection_index()]);
        let operation = self.value_kind_class(collection).and_then(|class| {
            collection::builtin_methods(function)
                .filter(|method| {
                    self.builtin_value_class(method.collection)
                        .is_some_and(|kernel| self.is_same_or_subclass(class, kernel))
                })
                .find_map(|method| method.with_default)
        })?;
        let mut args = args.to_vec();
        args.push(default);
        Some(self.checked_intrinsic_call(ctx, operation, name, args, span))
    }

    /// The classes text values have in this module.
    pub(super) fn text_classes(&self) -> Option<TextClasses> {
        Some(TextClasses {
            string: self.builtin_value_class(BuiltinValueClass::String)?,
            builder: self.builtin_value_class(BuiltinValueClass::StringBuilder)?,
            symbol: self.builtin_value_class(BuiltinValueClass::Symbol)?,
        })
    }

    /// Lowers a call of the text function `callee` with `args` to the first
    /// of its overloads `functions` whose parameters the arguments match,
    /// reporting a mismatch against the first when none does.
    pub(super) fn lower_text_call(
        &self,
        ctx: &mut FunctionContext,
        callee: &str,
        functions: &[TextFunction],
        args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        let Some(first) = functions.first() else {
            return Expr::Error { span };
        };
        let arity = first.params().len();
        if args.len() != arity {
            ctx.diagnostics
                .push(Self::arity_mismatch(callee, arity, args.len(), span));
            return Expr::Error { span };
        }
        // As at any declaration, a function with one overload takes a value
        // of a type that may be its parameter's and checks it there: the
        // `<object>` a `false-or(<character>)` reads as, say. A call with
        // several overloads to choose among sends instead.
        let mut args = args;
        if let ([function], Some(classes)) = (functions, self.text_classes()) {
            for (arg, param) in args.iter_mut().zip(function.params()) {
                let expected = classes.result_kind(*param);
                if !classes.arg_matches(*param, self.expr_kind(arg)) {
                    let value = core::mem::replace(arg, Expr::Error { span: arg.span() });
                    *arg = self.narrow(value, expected, None);
                }
            }
        }
        let function = functions
            .iter()
            .find(|function| {
                args.iter().enumerate().all(|(index, arg)| {
                    self.intrinsic_arg_matches(
                        Intrinsic::Text(**function),
                        index,
                        self.expr_kind(arg),
                    )
                })
            })
            .unwrap_or(first);
        self.checked_intrinsic_call(ctx, Intrinsic::Text(*function), callee, args, span)
    }

    /// Lowers `copy-sequence(s, start: p, end: q)` and
    /// `starts-with?(s, prefix, at: p)`, whose keyword arguments are
    /// optional. The string is bound to a hidden local, as a missing
    /// keyword's default reads it again: the start or the end of `s`.
    /// Arguments evaluate in source order.
    pub(super) fn lower_keyword_text_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        let (arity, accepted): (usize, &[&str]) = if callee == "copy-sequence" {
            (1, &["start", "end"])
        } else {
            (2, &["at"])
        };
        let mut valid = true;
        for (index, keyword) in keywords.iter().enumerate() {
            if !accepted.contains(&keyword.name.as_str()) {
                ctx.diagnostics
                    .push(Self::unexpected_keyword(callee, keyword));
                valid = false;
            } else if keywords[..index]
                .iter()
                .any(|earlier| earlier.name == keyword.name)
            {
                ctx.diagnostics.push(
                    Diagnostic::error(keyword.span, DiagnosticCode::DuplicateKeywordArgument)
                        .with_arg(DiagnosticArg::text("keyword", keyword.name.clone())),
                );
                valid = false;
            }
        }
        if args.len() != arity {
            ctx.diagnostics
                .push(Self::arity_mismatch(callee, arity, args.len(), span));
            valid = false;
        }
        if !valid {
            return Expr::Error { span };
        }
        let scope_start = ctx.scope_start();
        let string = self.lower_expr(ctx, &args[0]);
        let string_kind = self.expr_kind(&string);
        let name = format!("{TEXT_STRING_LOCAL}@{}", span.start);
        let bound = self.bind_hidden_local(ctx, id, &name, string, args[0].span());
        let read = || Expr::Local {
            local: bound.local,
            result_kind: string_kind,
            callable_signature: None,
            span: args[0].span(),
        };
        let keyword = |name: &str| keywords.iter().find(|keyword| keyword.name == name);
        let call = |this: &mut Self,
                    ctx: &mut FunctionContext,
                    function: TextFunction,
                    args: Vec<Expr>,
                    span: Span| {
            this.checked_intrinsic_call(ctx, Intrinsic::Text(function), callee, args, span)
        };
        let result = if callee == "copy-sequence" {
            let start = match keyword("start") {
                Some(start) => {
                    let position = self.lower_expr(ctx, &start.value);
                    call(
                        self,
                        ctx,
                        TextFunction::CheckPosition,
                        vec![read(), position],
                        start.span,
                    )
                }
                None => call(self, ctx, TextFunction::StartPosition, vec![read()], span),
            };
            let end = match keyword("end") {
                Some(end) => self.lower_expr(ctx, &end.value),
                None => call(self, ctx, TextFunction::EndPosition, vec![read()], span),
            };
            call(
                self,
                ctx,
                TextFunction::CopyRange,
                vec![read(), start, end],
                span,
            )
        } else {
            let prefix = self.lower_expr(ctx, &args[1]);
            let at = match keyword("at") {
                Some(at) => self.lower_expr(ctx, &at.value),
                None => call(self, ctx, TextFunction::StartPosition, vec![read()], span),
            };
            call(
                self,
                ctx,
                TextFunction::StartsWith,
                vec![read(), prefix, at],
                span,
            )
        };
        ctx.hide_locals_from(scope_start);
        if matches!(result, Expr::Error { .. }) {
            return result;
        }
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(bound)],
                result,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Lowers Dylan's `truncate/(a, b)`, `floor/`, `ceiling/` or `round/`:
    /// the quotient rounded as named and the remainder `a - q * b`, as two
    /// `<integer>` values. It is written as the Loko it abbreviates:
    ///
    /// ```text
    /// let dividend :: <integer> = a; let divisor :: <integer> = b;
    /// if (divisor = 0) signal(make(<division-by-zero-error>, dividend: dividend))
    /// elseif (divisor = -1) %values(- dividend, 0)
    /// else %values(%floor/-quotient(dividend, divisor),
    ///              %floor/-remainder(dividend, divisor)) end
    /// ```
    ///
    /// so a zero divisor signals a `<division-by-zero-error>` whose
    /// `use-value` supplies the results, and the only quotient outside the
    /// integers, `- i64::MIN`, signals `type-error.overflow` as negation
    /// does. The runtime host computes the other results.
    pub(super) fn lower_integer_division(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        rounding: Rounding,
        args: &[ast::Expr],
        span: Span,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        let [dividend_arg, divisor_arg] = args else {
            ctx.diagnostics
                .push(Self::arity_mismatch(rounding.name(), 2, args.len(), span));
            return Expr::Error { span };
        };
        let dividend = format!("{DIVISION_DIVIDEND_LOCAL}@{}", span.start);
        let divisor = format!("{DIVISION_DIVISOR_LOCAL}@{}", span.start);
        let name = |name: &str| ast::Expr::Name {
            id,
            name: name.into(),
            span,
        };
        let int = |value: i64| ast::Expr::Number { id, value, span };
        let integer = || ast::TypeExpr::Named {
            name: "<integer>".into(),
            span,
        };
        let bind = |local: &str, value: &ast::Expr| {
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Local,
                local,
                &id.raw().to_string(),
            );
            ast::Statement::Let(Box::new(ast::Let {
                id,
                definition,
                name: local.into(),
                pattern: ast::LetPattern::Name(ast::LetBinding {
                    definition,
                    name: local.into(),
                    type_annotation: Some(integer()),
                    span,
                }),
                type_annotation: Some(integer()),
                value: value.clone(),
                span: value.span(),
            }))
        };
        let block = |result: ast::Expr| ast::Block {
            id,
            statements: Vec::new(),
            result,
            span,
        };
        let is = |value: i64| ast::Expr::Compare {
            id,
            op: ast::CompareOp::Eq,
            lhs: Box::new(name(&divisor)),
            rhs: Box::new(int(value)),
            span,
        };
        let values = |values: Vec<ast::Expr>| ast::Expr::Call {
            id,
            callee: KERNEL_VALUES.into(),
            args: values,
            keywords: Vec::new(),
            span,
        };
        let part = |function: IntegerDivision| ast::Expr::Call {
            id,
            callee: integer_division_name(function),
            args: vec![name(&dividend), name(&divisor)],
            keywords: Vec::new(),
            span,
        };
        let by_zero = ast::Expr::Signal {
            id,
            condition: Box::new(ast::Expr::MakeObject {
                id,
                class: Box::new(ast::Expr::ClassName {
                    id,
                    class_name: ConditionClass::DivisionByZeroError.name().into(),
                    span,
                }),
                fields: vec![ast::KeywordArg {
                    id,
                    name: "dividend".into(),
                    value: name(&dividend),
                    span,
                }],
                span,
            }),
            span,
        };
        let negated = values(vec![
            ast::Expr::UnaryMinus {
                id,
                expr: Box::new(name(&dividend)),
                span,
            },
            int(0),
        ]);
        let divided = values(vec![
            part(IntegerDivision::quotient(rounding)),
            part(IntegerDivision::remainder(rounding)),
        ]);
        let tree = ast::Expr::Block {
            id,
            exit: None,
            body: Box::new(ast::Block {
                id,
                statements: vec![bind(&dividend, dividend_arg), bind(&divisor, divisor_arg)],
                result: ast::Expr::If {
                    id,
                    arms: vec![
                        ast::CondArm {
                            test: is(0),
                            body: block(by_zero),
                            span,
                        },
                        ast::CondArm {
                            test: is(-1),
                            body: block(negated),
                            span,
                        },
                    ],
                    else_body: Some(Box::new(block(divided))),
                    span,
                },
                span,
            }),
            cleanup: None,
            span,
        };
        self.lower_expr_expected_results(ctx, &tree, expected_results)
    }

    /// Checks `args` against what `intrinsic` takes, reporting mismatches as
    /// arguments of `callee`, and builds the call.
    pub(super) fn checked_intrinsic_call(
        &self,
        ctx: &mut FunctionContext,
        intrinsic: Intrinsic,
        callee: &str,
        args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        let args = args
            .into_iter()
            .enumerate()
            .map(|(index, arg)| self.lower_intrinsic_arg(intrinsic, index, arg))
            .collect::<Vec<_>>();
        for (index, arg) in args.iter().enumerate() {
            let actual = self.expr_kind(arg);
            if !self.intrinsic_arg_matches(intrinsic, index, actual) {
                ctx.diagnostics.push(
                    Diagnostic::error(arg.span(), DiagnosticCode::FunctionArgumentTypeMismatch)
                        .with_arg(DiagnosticArg::text("function", callee.to_string()))
                        .with_arg(DiagnosticArg::unsigned(
                            "argument_index",
                            u64::try_from(index + 1).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::text(
                            "expected",
                            intrinsic_expected_name(intrinsic, index),
                        ))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                );
            }
        }
        Expr::IntrinsicCall {
            intrinsic,
            args,
            result_kind: self.intrinsic_result_kind(intrinsic),
            span,
        }
    }

    pub(super) fn lower_float_call(
        &self,
        ctx: &mut FunctionContext,
        builtin: FloatBuiltin,
        args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        if args.len() != builtin.arity() {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::FunctionArityMismatch)
                    .with_arg(DiagnosticArg::text("callee", builtin.name()))
                    .with_arg(DiagnosticArg::unsigned(
                        "expected_count",
                        u64::try_from(builtin.arity()).unwrap_or(u64::MAX),
                    ))
                    .with_arg(DiagnosticArg::unsigned(
                        "actual_count",
                        u64::try_from(args.len()).unwrap_or(u64::MAX),
                    )),
            );
            return Expr::Error { span };
        }
        // Literals adopt a single-float partner's format, as for arithmetic.
        let single = args.iter().any(|arg| self.expr_kind(arg) == ValueKind::F32);
        let mut args = args;
        if single {
            adapt_literal_args(&mut args, core::iter::repeat(Some(&ValueKind::F32)));
        }
        let mut valid = true;
        for (index, arg) in args.iter().enumerate() {
            let actual = self.expr_kind(arg);
            if !matches!(actual, ValueKind::F64 | ValueKind::F32 | ValueKind::Error) {
                valid = false;
                ctx.diagnostics.push(
                    Diagnostic::error(arg.span(), DiagnosticCode::FunctionArgumentTypeMismatch)
                        .with_arg(DiagnosticArg::text("function", builtin.name()))
                        .with_arg(DiagnosticArg::unsigned(
                            "argument_index",
                            u64::try_from(index + 1).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::text("expected", "<float>"))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                );
            }
        }
        if !valid {
            return Expr::Error { span };
        }
        // Mixed formats widen to binary64.
        if args.iter().any(|arg| self.expr_kind(arg) == ValueKind::F64) {
            args = args
                .into_iter()
                .map(|arg| {
                    if self.expr_kind(&arg) == ValueKind::F32 {
                        promote_operand(arg, NumericKind::SingleFloat, NumericKind::Float)
                    } else {
                        arg
                    }
                })
                .collect();
        }
        Expr::FloatCall {
            builtin,
            args,
            span,
        }
    }

    pub(super) fn lower_intrinsic_arg(
        &self,
        intrinsic: Intrinsic,
        index: usize,
        arg: Expr,
    ) -> Expr {
        if index == 0
            && matches!(
                intrinsic,
                Intrinsic::GenericFunctionName | Intrinsic::GenericFunctionMethods
            )
            && let Some(generic) = self.generic_metaobject_arg(&arg)
        {
            return Expr::GenericFunctionObject {
                generic,
                span: arg.span(),
            };
        }
        arg
    }

    pub(super) fn generic_metaobject_arg(&self, arg: &Expr) -> Option<GenericFunctionId> {
        match self.expr_kind(arg) {
            ValueKind::KnownCallable(KnownCallable::GenericFunction(generic))
            | ValueKind::GenericFunctionObject(generic) => Some(generic),
            _ => None,
        }
    }

    pub(super) fn intrinsic_result_kind(&self, intrinsic: Intrinsic) -> ValueKind {
        match intrinsic {
            Intrinsic::ClassName
            | Intrinsic::SlotName
            | Intrinsic::SlotType
            | Intrinsic::SlotInitKeyword
            | Intrinsic::SlotGetter
            | Intrinsic::GenericFunctionName
            | Intrinsic::FloatToString
            | Intrinsic::IntegerToString
            | Intrinsic::Concatenate
            | Intrinsic::TypeName => self
                .builtin_value_class(BuiltinValueClass::String)
                .map_or(ValueKind::Error, ValueKind::String),
            Intrinsic::ClassDirectSlots
            | Intrinsic::ClassEffectiveSlots
            | Intrinsic::GenericFunctionMethods
            | Intrinsic::MethodSpecializers => self
                .builtin_value_class(BuiltinValueClass::Vector)
                .map_or(ValueKind::Error, ValueKind::Vector),
            Intrinsic::SlotMutable
            | Intrinsic::InstanceOfType
            | Intrinsic::CharCompare(_)
            | Intrinsic::PositionCompare(_) => ValueKind::Bool,
            Intrinsic::CollectionSize
            | Intrinsic::CharToInteger
            | Intrinsic::PositionToInteger
            | Intrinsic::IntegerDivision(_) => ValueKind::I64,
            Intrinsic::Text(function) => self.text_classes().map_or(ValueKind::Error, |classes| {
                classes.result_kind(function.result())
            }),
            Intrinsic::StringStep => ValueKind::Char,
            Intrinsic::TableVersion | Intrinsic::TablePositions | Intrinsic::TableNextPosition => {
                ValueKind::I64
            }
            Intrinsic::TablePositionValue | Intrinsic::TablePositionKey => ValueKind::Any,
            Intrinsic::VectorConstant => ValueKind::Bool,
            Intrinsic::MakeVector => self
                .builtin_value_class(BuiltinValueClass::Vector)
                .map_or(ValueKind::Error, ValueKind::Vector),
            Intrinsic::MakeStretchyVector => self
                .builtin_value_class(BuiltinValueClass::StretchyVector)
                .map_or(ValueKind::Error, ValueKind::Object),
            Intrinsic::MakeTable => self
                .builtin_value_class(BuiltinValueClass::Table)
                .map_or(ValueKind::Error, ValueKind::Object),
            Intrinsic::TableKeyExists | Intrinsic::TableRemoveKey => ValueKind::Bool,
            Intrinsic::ListPair => self
                .builtin_value_class(BuiltinValueClass::Pair)
                .map_or(ValueKind::Error, ValueKind::Object),
            Intrinsic::EmptyList => self
                .builtin_value_class(BuiltinValueClass::EmptyList)
                .map_or(ValueKind::Error, ValueKind::Object),
            Intrinsic::ListHead
            | Intrinsic::ListTail
            | Intrinsic::ListHeadSetter
            | Intrinsic::ListTailSetter => ValueKind::Any,
            Intrinsic::StretchyAdd => self
                .builtin_value_class(BuiltinValueClass::StretchyVector)
                .map_or(ValueKind::Error, ValueKind::Object),
            Intrinsic::LimitedIntegerBase => self
                .builtin_value_class(BuiltinValueClass::Integer)
                .map_or(ValueKind::Error, ValueKind::ClassObject),
            Intrinsic::SubclassTypeClass => ValueKind::ClassObject(OBJECT_CLASS_ID),
            Intrinsic::ObjectClass
            | Intrinsic::ClassDirectSuperclass
            | Intrinsic::SlotSetter
            | Intrinsic::MethodGenericFunction
            | Intrinsic::VectorElement
            | Intrinsic::VectorElementOr
            | Intrinsic::VectorElementSetter
            | Intrinsic::TableElement
            | Intrinsic::TableElementOr
            | Intrinsic::TableElementSetter
            | Intrinsic::Unsupplied
            | Intrinsic::KeywordAbsent
            | Intrinsic::LimitedIntegerMin
            | Intrinsic::LimitedIntegerMax => ValueKind::Any,
        }
    }

    /// The collection a value of kind `actual` is, by its static class: a
    /// `<vector>` (a `<stretchy-vector>` too) or a `<table>`.
    pub(super) fn collection_kind(&self, actual: ValueKind) -> Option<CollectionKind> {
        let class = match actual {
            ValueKind::String(_) => return Some(CollectionKind::String),
            ValueKind::Vector(class) | ValueKind::Object(class) => class,
            _ => return None,
        };
        let is = |kind| {
            self.builtin_value_class(kind)
                .is_some_and(|builtin| self.is_same_or_subclass(class, builtin))
        };
        if is(BuiltinValueClass::Vector) {
            Some(CollectionKind::Vector)
        } else if is(BuiltinValueClass::Table) {
            Some(CollectionKind::Table)
        } else {
            None
        }
    }

    /// Whether `actual` is a type object: a class object, or a value
    /// declared as `<type>` or one of its subclasses.
    pub(super) fn is_type_object_kind(&self, actual: ValueKind) -> bool {
        matches!(actual, ValueKind::ClassObject(_) | ValueKind::Any)
            || self.is_builtin_subclass_instance(actual, BuiltinValueClass::Type)
    }

    /// Whether `actual` is the object kind of the built-in class `class` or
    /// a built-in subclass of it.
    pub(super) fn is_builtin_subclass_instance(
        &self,
        actual: ValueKind,
        class: BuiltinValueClass,
    ) -> bool {
        matches!(actual, ValueKind::Object(id)
            if self.builtin_value_class(class).is_some_and(|class| self.is_same_or_subclass(id, class)))
    }

    /// Whether `actual` is the object kind of the built-in class `class`,
    /// as a value declared with that class's name has.
    pub(super) fn is_builtin_instance(&self, actual: ValueKind, class: BuiltinValueClass) -> bool {
        matches!(actual, ValueKind::Object(id) if Some(id) == self.builtin_value_class(class))
    }

    pub(super) fn intrinsic_arg_matches(
        &self,
        intrinsic: Intrinsic,
        index: usize,
        actual: ValueKind,
    ) -> bool {
        if actual == ValueKind::Error {
            return true;
        }
        match (intrinsic, index) {
            (Intrinsic::ObjectClass, 0) => matches!(
                actual,
                ValueKind::Any
                    | ValueKind::I64
                    | ValueKind::F64
                    | ValueKind::I32
                    | ValueKind::U32
                    | ValueKind::F32
                    | ValueKind::String(_)
                    | ValueKind::Symbol(_)
                    | ValueKind::Vector(_)
                    | ValueKind::Object(_)
                    | ValueKind::ClassObject(_)
                    | ValueKind::GenericFunctionObject(_)
                    | ValueKind::MethodObject(_)
                    | ValueKind::SlotDescriptorObject { .. }
                    | ValueKind::Callable
                    | ValueKind::KnownCallable(_)
            ),
            (
                Intrinsic::ClassName
                | Intrinsic::ClassDirectSuperclass
                | Intrinsic::ClassDirectSlots
                | Intrinsic::ClassEffectiveSlots,
                0,
            ) => {
                // A value declared `<class>` is a class object too.
                matches!(actual, ValueKind::ClassObject(_) | ValueKind::Any)
                    || self.is_builtin_instance(actual, BuiltinValueClass::Class)
            }
            (
                Intrinsic::SlotName
                | Intrinsic::SlotType
                | Intrinsic::SlotInitKeyword
                | Intrinsic::SlotMutable
                | Intrinsic::SlotGetter
                | Intrinsic::SlotSetter,
                0,
            ) => matches!(
                actual,
                ValueKind::SlotDescriptorObject { .. } | ValueKind::Any
            ),
            // A value declared `<generic-function>`, such as a
            // `<no-applicable-method>`'s generic, is the metaobject too.
            (Intrinsic::GenericFunctionName | Intrinsic::GenericFunctionMethods, 0) => {
                matches!(actual, ValueKind::GenericFunctionObject(_) | ValueKind::Any)
                    || self.is_builtin_instance(actual, BuiltinValueClass::GenericFunction)
            }
            (Intrinsic::MethodGenericFunction | Intrinsic::MethodSpecializers, 0) => {
                matches!(actual, ValueKind::MethodObject(_) | ValueKind::Any)
                    || self.is_builtin_instance(actual, BuiltinValueClass::Method)
            }
            // A string's size is its own text operation.
            (Intrinsic::CollectionSize, 0) => matches!(
                self.collection_kind(actual),
                Some(CollectionKind::Vector | CollectionKind::Table)
            ),
            (Intrinsic::VectorElement | Intrinsic::VectorElementOr, 0)
            | (Intrinsic::VectorElementSetter, 1) => {
                self.collection_kind(actual) == Some(CollectionKind::Vector)
            }
            (
                Intrinsic::TableVersion
                | Intrinsic::TablePositions
                | Intrinsic::TableNextPosition
                | Intrinsic::TablePositionValue
                | Intrinsic::TablePositionKey,
                0,
            ) => self.collection_kind(actual) == Some(CollectionKind::Table),
            (
                Intrinsic::TableNextPosition
                | Intrinsic::TablePositionValue
                | Intrinsic::TablePositionKey,
                _,
            ) => actual == ValueKind::I64,
            (Intrinsic::VectorConstant, 0) => {
                self.collection_kind(actual) == Some(CollectionKind::Vector)
            }
            (Intrinsic::StretchyAdd, 0) => {
                self.is_builtin_subclass_instance(actual, BuiltinValueClass::StretchyVector)
            }
            (
                Intrinsic::TableElement
                | Intrinsic::TableElementOr
                | Intrinsic::TableKeyExists
                | Intrinsic::TableRemoveKey,
                0,
            )
            | (Intrinsic::TableElementSetter, 1) => {
                self.collection_kind(actual) == Some(CollectionKind::Table)
            }
            // Any value boxes to the `<object>` an element, a key or a
            // default is.
            (Intrinsic::VectorElementOr | Intrinsic::TableElementOr, 2)
            | (Intrinsic::VectorElementSetter | Intrinsic::TableElementSetter, 0)
            | (
                Intrinsic::StretchyAdd
                | Intrinsic::TableElement
                | Intrinsic::TableElementOr
                | Intrinsic::TableKeyExists
                | Intrinsic::TableRemoveKey,
                1,
            )
            | (Intrinsic::TableElementSetter, 2)
            | (Intrinsic::MakeVector | Intrinsic::MakeStretchyVector, 1) => {
                !matches!(actual, ValueKind::Error)
            }
            (Intrinsic::VectorElement | Intrinsic::VectorElementOr, 1)
            | (Intrinsic::VectorElementSetter, 2)
            | (Intrinsic::MakeVector | Intrinsic::MakeStretchyVector, 0)
            | (Intrinsic::IntegerToString, 0) => {
                matches!(actual, ValueKind::I64 | ValueKind::I32 | ValueKind::U32)
            }
            (Intrinsic::FloatToString, 0) => matches!(actual, ValueKind::F64 | ValueKind::F32),
            (Intrinsic::Concatenate, 0 | 1) => matches!(actual, ValueKind::String(_)),
            (Intrinsic::InstanceOfType, 0) => true,
            (Intrinsic::InstanceOfType, 1) | (Intrinsic::TypeName, 0) => {
                self.is_type_object_kind(actual)
            }
            (
                Intrinsic::LimitedIntegerBase
                | Intrinsic::LimitedIntegerMin
                | Intrinsic::LimitedIntegerMax,
                0,
            ) => {
                actual == ValueKind::Any
                    || self
                        .is_builtin_subclass_instance(actual, BuiltinValueClass::LimitedIntegerType)
            }
            (Intrinsic::SubclassTypeClass, 0) => {
                actual == ValueKind::Any
                    || self.is_builtin_subclass_instance(actual, BuiltinValueClass::SubclassType)
            }
            (Intrinsic::Text(function), index) => {
                let classes = self.text_classes();
                function
                    .params()
                    .get(index)
                    .zip(classes)
                    .is_some_and(|(kind, classes)| classes.arg_matches(*kind, actual))
            }
            (Intrinsic::CharCompare(_), 0 | 1) | (Intrinsic::CharToInteger, 0) => {
                actual == ValueKind::Char
            }
            (Intrinsic::PositionCompare(_), 0 | 1) | (Intrinsic::PositionToInteger, 0) => {
                actual == ValueKind::Position
            }
            (Intrinsic::IntegerDivision(_), 0 | 1) => {
                matches!(actual, ValueKind::I64 | ValueKind::I32 | ValueKind::U32)
            }
            (Intrinsic::ListHead | Intrinsic::ListTail, 0) => {
                self.is_builtin_subclass_instance(actual, BuiltinValueClass::List)
            }
            (Intrinsic::ListHeadSetter | Intrinsic::ListTailSetter, 1) => {
                self.is_builtin_subclass_instance(actual, BuiltinValueClass::Pair)
            }
            // Any value boxes to the `<object>` a pair holds.
            (Intrinsic::ListPair, 0 | 1)
            | (Intrinsic::ListHeadSetter | Intrinsic::ListTailSetter, 0) => {
                !matches!(actual, ValueKind::Error)
            }
            _ => false,
        }
    }

    /// Lowers `signal(condition)`.
    ///
    /// Handlers are found dynamically, so any statically known object may be
    /// signalled anywhere. A signal never returns: its result kinds are only a
    /// placeholder that lets it sit in any expression position. They come from
    /// the innermost lexical restart accepting the condition, then from the
    /// context, and are adopted from a sibling branch where one exists.
    pub(super) fn lower_signal(
        &mut self,
        ctx: &mut FunctionContext,
        condition: &ast::Expr,
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let condition = self.lower_expr(ctx, condition);
        self.signal_lowered(ctx, condition, expected_results, span)
    }

    /// Signals `condition`, already lowered; see [`Self::lower_signal`].
    pub(super) fn signal_lowered(
        &mut self,
        ctx: &mut FunctionContext,
        condition: Expr,
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let condition_class = match self.expr_kind(&condition) {
            ValueKind::Object(class) => class,
            ValueKind::Error => ClassId(u32::MAX),
            _ => {
                ctx.diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::SignalConditionTypeMismatch).with_arg(
                        DiagnosticArg::text("actual", self.kind_name(self.expr_kind(&condition))),
                    ),
                );
                ClassId(u32::MAX)
            }
        };
        let (result_kinds, result_callable_sigs) = ctx
            .matching_restart(condition_class, self)
            .map(|restart| (restart.result_kinds, restart.result_callable_sigs))
            // A signal statement resumes with the values a restart supplies,
            // whatever they are, as it always has.
            .or_else(|| {
                expected_results
                    .filter(|kinds| !kinds.is_empty())
                    .map(|kinds| (kinds.to_vec(), vec![None; kinds.len()]))
            })
            .unwrap_or_else(|| {
                let kinds = provisional_open_result_kinds();
                let sigs = vec![None; kinds.len()];
                (kinds, sigs)
            });
        Expr::Signal {
            condition: Box::new(condition),
            condition_class,
            result_kinds,
            result_callable_sigs,
            span,
        }
    }

    /// Lowers `string-to-integer(s)` and `string-to-integer(s, default:
    /// d)`, common Dylan's: the value of the optional sign and decimal
    /// digits `s` starts with, up to the first character that is not a
    /// digit. A string that starts with no integer answers `d`, or without
    /// one signals a `<simple-error>`. The string and the default are each
    /// evaluated once, in order; the result is an `<integer>` unless the
    /// default is not one, when it is an `<object>`.
    pub(super) fn lower_string_to_integer(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        const CALLEE: &str = "string-to-integer";
        let mut valid = true;
        for (index, keyword) in keywords.iter().enumerate() {
            if keyword.name != "default" {
                ctx.diagnostics
                    .push(Self::unexpected_keyword(CALLEE, keyword));
                valid = false;
            } else if keywords[..index]
                .iter()
                .any(|earlier| earlier.name == keyword.name)
            {
                ctx.diagnostics.push(
                    Diagnostic::error(keyword.span, DiagnosticCode::DuplicateKeywordArgument)
                        .with_arg(DiagnosticArg::text("keyword", keyword.name.clone())),
                );
                valid = false;
            }
        }
        let [string] = args else {
            ctx.diagnostics
                .push(Self::arity_mismatch(CALLEE, 1, args.len(), span));
            return Expr::Error { span };
        };
        if !valid {
            return Expr::Error { span };
        }
        let scope = ctx.scope_start();
        let string_span = string.span();
        let string = self.lower_expr(ctx, string);
        let Some(string_class) = self.builtin_value_class(BuiltinValueClass::String) else {
            return Expr::Error { span };
        };
        let string = self.narrow(string, ValueKind::String(string_class), None);
        let name = format!("{CALLEE} string@{}", span.start);
        let bound = self.bind_hidden_local(ctx, id, &name, string, string_span);
        let read = Expr::Local {
            local: bound.local,
            result_kind: ctx.local_kind(bound.local),
            callable_signature: None,
            span: string_span,
        };
        let mut lets = vec![bound];
        let test = self.checked_intrinsic_call(
            ctx,
            Intrinsic::Text(TextFunction::IsIntegerText),
            CALLEE,
            vec![read.clone()],
            span,
        );
        let mut integer = self.checked_intrinsic_call(
            ctx,
            Intrinsic::Text(TextFunction::StringToInteger),
            CALLEE,
            vec![read],
            span,
        );
        let otherwise = match keywords.first() {
            Some(default) => {
                let value = self.lower_expr(ctx, &default.value);
                let default_name = format!("{CALLEE} default@{}", span.start);
                let default_span = default.value.span();
                let bound = self.bind_hidden_local(ctx, id, &default_name, value, default_span);
                let kind = ctx.local_kind(bound.local);
                lets.push(bound);
                let read = Expr::Local {
                    local: lets[1].local,
                    result_kind: kind,
                    callable_signature: None,
                    span: default_span,
                };
                if matches!(kind, ValueKind::I64 | ValueKind::I32 | ValueKind::U32) {
                    let from = NumericKind::of(kind).unwrap_or(NumericKind::Integer);
                    promote_operand(read, from, NumericKind::Integer)
                } else {
                    // An integer or the default, as an `<object>`.
                    integer = Expr::Cast {
                        site: SiteId::PENDING,
                        value: Box::new(integer),
                        class: OBJECT_CLASS_ID,
                        explicit: false,
                        span,
                    };
                    if kind == ValueKind::Any {
                        read
                    } else {
                        Expr::Cast {
                            site: SiteId::PENDING,
                            value: Box::new(read),
                            class: OBJECT_CLASS_ID,
                            explicit: false,
                            span: default_span,
                        }
                    }
                }
            }
            None => {
                let error_args = [
                    ast::Expr::String {
                        id,
                        value: "string-to-integer: %= does not start with an integer".into(),
                        span,
                    },
                    ast::Expr::Name {
                        id,
                        name: name.clone(),
                        span: string_span,
                    },
                ];
                self.lower_error(ctx, id, &error_args, Some(&[ValueKind::I64]), span)
            }
        };
        ctx.hide_locals_from(scope);
        let call = Expr::If {
            condition: Box::new(test),
            refinement: None,
            then_branch: Box::new(integer),
            else_branch: Box::new(otherwise),
            span,
        };
        with_lets(lets, call, span)
    }

    /// Lowers Dylan's `concatenate(sequence, more, …)`: a new collection of
    /// the first sequence's kind holding the elements of each in turn.
    /// Strings and characters typing knows join inline, two at a time;
    /// any other sequences join through the kernel library's
    /// `concatenate-two`. When the program's own methods join the built-in
    /// `concatenate` generic, a call of two arguments that may be of one of
    /// its classes, an `<object>` among them, sends to the generic, as it
    /// did before sequences joined.
    pub(super) fn lower_concatenate(
        &mut self,
        ctx: &mut FunctionContext,
        args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        const CALLEE: &str = "concatenate";
        if args.is_empty() {
            ctx.diagnostics
                .push(Self::arity_mismatch(CALLEE, 1, 0, span));
            return Expr::Error { span };
        }
        let text = |kind: ValueKind| {
            matches!(
                kind,
                ValueKind::String(_) | ValueKind::Char | ValueKind::Error
            )
        };
        if args.len() >= 2 && args.iter().all(|arg| text(self.expr_kind(arg))) {
            let mut args = args.into_iter();
            let mut joined = args.next().expect("there are arguments");
            for next in args {
                joined = self
                    .lower_intrinsic_call(ctx, CALLEE, &[joined, next], span)
                    .unwrap_or(Expr::Error { span });
            }
            return joined;
        }
        if args.len() == 2
            && !self.kernel_scope
            && self.program_method_names.iter().any(|name| name == CALLEE)
            && self.sends_to_built_in_generic(CALLEE, &args)
            && let Some(generic) = self.built_in_generic_named(CALLEE)
            && let Some(symbol) = self
                .generic_symbols
                .iter()
                .find(|symbol| symbol.id == generic)
                .cloned()
        {
            return self.lower_generic_send(ctx, &symbol, args, CALLEE, span);
        }
        let Some(two) = self.kernel_library_function("concatenate-two") else {
            return Expr::Error { span };
        };
        let mut args = args.into_iter();
        let first = args.next().expect("there are arguments");
        let mut rest = args.collect::<Vec<_>>();
        // One sequence is copied, as joining it to nothing.
        if rest.is_empty() {
            rest.push(Expr::IntrinsicCall {
                intrinsic: Intrinsic::EmptyList,
                args: Vec::new(),
                result_kind: self.intrinsic_result_kind(Intrinsic::EmptyList),
                span,
            });
        }
        let mut joined = first;
        for next in rest {
            joined = self.lower_function_call(ctx, &two, vec![joined, next], CALLEE, span);
        }
        joined
    }

    /// A new list of `elements`, evaluated in order: `#()` for none, and
    /// otherwise a `<pair>` of the first and a list of the rest. A list
    /// literal `#(a, b)` and `list(a, b)` both make one.
    pub(super) fn lower_list(
        &self,
        ctx: &mut FunctionContext,
        elements: Vec<Expr>,
        span: Span,
    ) -> Expr {
        let mut list = Expr::IntrinsicCall {
            intrinsic: Intrinsic::EmptyList,
            args: Vec::new(),
            result_kind: self.intrinsic_result_kind(Intrinsic::EmptyList),
            span,
        };
        for element in elements.into_iter().rev() {
            list = self.checked_intrinsic_call(
                ctx,
                Intrinsic::ListPair,
                "list",
                vec![element, list],
                span,
            );
        }
        list
    }

    /// Lowers Dylan's `error`: `error(condition)` signals the condition,
    /// and `error(format-string, argument, …)` signals a `<simple-error>`
    /// holding the string and a vector of the arguments. Either way it
    /// does not return unless a handler supplies its values, so like
    /// `signal` it takes the result kinds its context expects.
    pub(super) fn lower_error(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        args: &[ast::Expr],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let Some((first, arguments)) = args.split_first() else {
            ctx.diagnostics
                .push(Self::arity_mismatch("error", 1, 0, span));
            return Expr::Error { span };
        };
        let first_value = self.lower_expr(ctx, first);
        if self.expr_kind(&first_value) == ValueKind::Any {
            return self.lower_untyped_error(
                ctx,
                id,
                first,
                first_value,
                arguments,
                expected_results,
                span,
            );
        }
        if !matches!(self.expr_kind(&first_value), ValueKind::String(_)) {
            if !arguments.is_empty() {
                for argument in arguments {
                    let _ = self.lower_expr(ctx, argument);
                }
                ctx.diagnostics
                    .push(Self::arity_mismatch("error", 1, args.len(), span));
                return Expr::Error { span };
            }
            return self.signal_lowered(ctx, first_value, expected_results, span);
        }
        // The format string, evaluated first, is read back from a local
        // whose name source cannot spell.
        let scope = ctx.scope_start();
        let name = format!("error format-string@{}", span.start);
        let bound = self.bind_hidden_local(ctx, id, &name, first_value, first.span());
        let condition = ast::Expr::MakeObject {
            id,
            class: Box::new(ast::Expr::ClassName {
                id,
                class_name: ConditionClass::SimpleError.name().into(),
                span,
            }),
            fields: vec![
                ast::KeywordArg {
                    id,
                    name: "format-string".into(),
                    value: ast::Expr::Name {
                        id,
                        name,
                        span: first.span(),
                    },
                    span,
                },
                ast::KeywordArg {
                    id,
                    name: "format-arguments".into(),
                    value: ast::Expr::Vector {
                        id,
                        elements: arguments.to_vec(),
                        span,
                    },
                    span,
                },
            ],
            span,
        };
        let condition = self.lower_expr(ctx, &condition);
        let signal = self.signal_lowered(ctx, condition, expected_results, span);
        ctx.hide_locals_from(scope);
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(bound)],
                result: signal,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Lowers `error(x, argument, …)` for an `x` typing does not know: a
    /// string signals a `<simple-error>` of it and the arguments, and
    /// anything else is signalled as the condition it must be (checked to
    /// be a `<condition>`, as a declaration would check it), the arguments
    /// left unevaluated.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_untyped_error(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        first: &ast::Expr,
        first_value: Expr,
        arguments: &[ast::Expr],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let scope = ctx.scope_start();
        let name = format!("error value@{}", span.start);
        let bound = self.bind_hidden_local(ctx, id, &name, first_value, first.span());
        let value = || ast::Expr::Name {
            id,
            name: name.clone(),
            span: first.span(),
        };
        let class = |class_name: &str| ast::Expr::ClassName {
            id,
            class_name: class_name.into(),
            span,
        };
        let cast = |class_name: &str| ast::Expr::Cast {
            id,
            target: ast::TypeExpr::Named {
                name: class_name.into(),
                span,
            },
            value: Box::new(value()),
            span,
        };
        let simple_error = ast::Expr::Signal {
            id,
            condition: Box::new(ast::Expr::MakeObject {
                id,
                class: Box::new(class(ConditionClass::SimpleError.name())),
                fields: vec![
                    ast::KeywordArg {
                        id,
                        name: "format-string".into(),
                        value: cast("<string>"),
                        span,
                    },
                    ast::KeywordArg {
                        id,
                        name: "format-arguments".into(),
                        value: ast::Expr::Vector {
                            id,
                            elements: arguments.to_vec(),
                            span,
                        },
                        span,
                    },
                ],
                span,
            }),
            span,
        };
        let condition = ast::Expr::Signal {
            id,
            condition: Box::new(cast(ConditionClass::Condition.name())),
            span,
        };
        // The test is the kernel's, whatever the program calls `instance?`.
        let Some(string) = self.builtin_value_class(BuiltinValueClass::String) else {
            return Expr::Error { span };
        };
        let test = Expr::InstanceOf {
            site: SiteId::PENDING,
            value: Box::new(Expr::Local {
                local: bound.local,
                result_kind: ValueKind::Any,
                callable_signature: None,
                span,
            }),
            class: string,
            conversion: false,
            span,
        };
        let refinement = self.true_branch_refinement(&test);
        let simple_error = self.lower_expr_expected_results(ctx, &simple_error, expected_results);
        let condition = self.lower_expr_expected_results(ctx, &condition, expected_results);
        let signal = Expr::If {
            condition: Box::new(test),
            refinement,
            then_branch: Box::new(simple_error),
            else_branch: Box::new(condition),
            span,
        };
        ctx.hide_locals_from(scope);
        with_lets(vec![bound], signal, span)
    }
}
