//! Numeric, float, bit-operation, range-check, and coercion/boxing lowering.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use execution_tape::program::Reg;

use crate::sem;
use crate::syntax::Span;
use crate::typing;
use interloko_model::condition::TypeErrorKind;
use interloko_model::type_object::{SingletonValue, TypeObject};
use interloko_model::types::IntRange;
use interloko_runtime::control::TypeErrorSite;

use super::*;

impl<'module> BodyLowering<'module> {
    /// The numeric method a send at `site` may run inline instead of
    /// dispatching: typing proved the dispatch and selected the method from
    /// every argument's exact class.
    ///
    /// Only a built-in numeric generic's own methods qualify. The generic is
    /// sealed over `<real>` ([`sem::GenericFunctionOrigin::admits_method`]),
    /// so no method can be more specific for numbers, and its methods come
    /// from the promotion rules, so every code unit has the same ones; the
    /// runtime layout, which an install under live frames must keep, fixes
    /// the method set. Inlining therefore runs what dispatch would.
    pub(super) fn inline_numeric_method(
        &self,
        generic: &sem::GenericFunction,
        site: sem::SiteId,
    ) -> Option<&'module sem::Method> {
        let decision = self.fact(site)?;
        if decision.verdict != typing::TypingVerdict::Proved
            || decision.rule != typing::TypingRule::DispatchCovered
            || generic.result_kinds.len() != 1
            || !matches!(generic.origin, sem::GenericFunctionOrigin::Numeric { .. })
        {
            return None;
        }
        let method = self
            .module
            .methods
            .get(decision.selected_method?.0 as usize)?;
        (method.generic == generic.id
            && matches!(method.origin, sem::MethodOrigin::Numeric { .. })
            && method.params.len() == generic.arity)
            .then_some(method)
    }

    /// Lowers `expr` if it is a send typing proved runs a built-in numeric
    /// method (see [`Self::inline_numeric_method`]), and `None`, having
    /// emitted nothing, otherwise.
    ///
    /// An inlined send's value is the method's own result, such as an
    /// unboxed `i64`, not yet converted to the generic's `<object>`: the
    /// caller converts it where it needs to. An operand that is itself such
    /// a send passes its result on the same way, so a chain of proved sends
    /// boxes only at its end. A send whose method cannot run inline after
    /// all dispatches, and its value has the generic's kind.
    pub(super) fn lower_numeric_send(
        &mut self,
        expr: &sem::Expr,
    ) -> Result<Option<Value>, LowerError> {
        let sem::Expr::GenericCall {
            generic,
            args,
            site,
            span,
        } = expr
        else {
            return Ok(None);
        };
        let generic_info = self
            .module
            .generics
            .get(generic.0 as usize)
            .ok_or_else(|| invalid_semantic("generic id is out of range"))?;
        let Some(method) = self.inline_numeric_method(generic_info, *site) else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            let value = match self.lower_numeric_send(arg)? {
                Some(value) => value,
                None => self.lower_expr(arg)?,
            };
            values.push(value);
        }
        if let Some(result) = self.lower_inline_numeric(method, &values, *span)? {
            self.record(*site, CheckCodegen::Inlined);
            return Ok(Some(result));
        }
        let mut regs = Vec::with_capacity(values.len());
        for (index, (value, arg)) in values.into_iter().zip(args).enumerate() {
            regs.push(self.coerce_generic_arg(value, generic_info, index, arg.span())?);
        }
        let result = self.alloc(self.value_kind(generic_info.result_kinds[0])?);
        self.send(generic_info, regs, vec![result.reg], *span, Some(*site))?;
        Ok(Some(result))
    }

    /// Runs `method`'s body inline on `args`: each argument converts to its
    /// parameter's kind (unboxing a boxed number), the promotion rules'
    /// operation runs directly, and its result has the method's own kind;
    /// the caller converts it to the generic's. The body's own checks, such
    /// as overflow, stay.
    ///
    /// Returns `None`, having emitted nothing, when an argument has a kind
    /// that cannot convert to its parameter's.
    pub(super) fn lower_inline_numeric(
        &mut self,
        method: &'module sem::Method,
        args: &[Value],
        span: Span,
    ) -> Result<Option<Value>, LowerError> {
        let mut params = Vec::with_capacity(args.len());
        for (param, arg) in method.params.iter().zip(args) {
            let local = method
                .locals
                .get(param.0 as usize)
                .ok_or_else(|| invalid_semantic("method parameter local id is out of range"))?;
            let kind = self.value_kind(local.kind)?;
            let converts = arg.kind == kind
                || arg.kind == ValueKind::Any
                || (kind == ValueKind::I64 && matches!(arg.kind, ValueKind::I32 | ValueKind::U32));
            if !converts {
                return Ok(None);
            }
            params.push((*param, kind));
        }
        // The generated body has no source of its own; what it does (and
        // any overflow it reports) belongs to the call.
        let Some(body) = method
            .body
            .statements
            .is_empty()
            .then(|| respan_numeric_body(&method.body.result, span))
            .flatten()
        else {
            return Ok(None);
        };
        let mut bound = Vec::with_capacity(args.len());
        for ((param, kind), arg) in params.into_iter().zip(args) {
            bound.push((param, self.coerce_value(*arg, kind, span)?));
        }
        let locals = core::mem::replace(&mut self.source_locals, &method.locals);
        let regs = core::mem::replace(&mut self.local_regs, vec![None; method.locals.len()]);
        // The method's own checks are decided by its typing, which knows
        // nothing of this call; they stay, and stay the method's sites.
        let owner = self.owner.take();
        let site_owner = self.site_owner.replace(method.definition);
        let result = (|| {
            for (param, value) in bound {
                self.set_local(param, value)?;
            }
            self.lower_expr(&body)
        })();
        self.source_locals = locals;
        self.local_regs = regs;
        self.owner = owner;
        self.site_owner = site_owner;
        result.map(Some)
    }

    pub(super) fn coerce_value(
        &mut self,
        value: Value,
        expected: ValueKind,
        span: Span,
    ) -> Result<Value, LowerError> {
        if value.kind == expected {
            return Ok(value);
        }
        if matches!(
            (value.kind, expected),
            (ValueKind::Function(Some(_)), ValueKind::Function(None))
                | (ValueKind::Closure(Some(_)), ValueKind::Closure(None))
        ) {
            return Ok(value);
        }
        // A callable read from somewhere lowering types only by its register
        // (a slot, a generic's result) takes the signature sem checked it
        // against. The label is static: calls through any callable value
        // check the class results they rely on, and the tape checks the
        // register kinds.
        if matches!(
            (value.kind, expected),
            (ValueKind::Closure(None), ValueKind::Closure(Some(_)))
        ) {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        // Sem accepts a callable for another signature when its parameters
        // are at least as wide and its results at most as wide, and every
        // pair shares a register type, so the value only changes its static
        // signature. Calls through it check the class results they rely on.
        if let (ValueKind::Function(Some(actual)), ValueKind::Function(Some(wanted)))
        | (ValueKind::Closure(Some(actual)), ValueKind::Closure(Some(wanted))) =
            (value.kind, expected)
            && let (Some(actual), Some(wanted)) = (
                self.ids.call_sigs.get(actual.0 as usize),
                self.ids.call_sigs.get(wanted.0 as usize),
            )
            && callable_registers_agree(actual, wanted)
        {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        if let (ValueKind::Object(Some(actual)), ValueKind::Object(Some(expected_class))) =
            (value.kind, expected)
            && self.module.is_same_or_subclass(actual, expected_class)
        {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        if let (ValueKind::Object(Some(actual)), ValueKind::Object(Some(expected_class))) =
            (value.kind, expected)
            && self.module.classes_may_overlap(actual, expected_class)
        {
            let type_error = self.coercion_error(class_expected(expected_class), span);
            let casted = self.alloc(expected);
            self.instructions.push(Instr::CastObject {
                dst: casted.reg,
                value: value.reg,
                input: value.kind,
                class: expected_class,
                type_error,
                span,
            });
            return Ok(casted);
        }
        if matches!(
            (value.kind, expected),
            (ValueKind::Object(Some(_)), ValueKind::Object(None))
        ) {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        if let (Some(actual), ValueKind::Object(Some(expected_class))) =
            (lowered_runtime_class(self.module, value.kind), expected)
            && self.module.is_same_or_subclass(actual, expected_class)
        {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        if matches!(expected, ValueKind::Object(None))
            && lowered_runtime_class(self.module, value.kind).is_some()
        {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        if expected == ValueKind::Any {
            return self.box_any(value, span);
        }
        // `<i32>` and `<u32>` are `<integer>`s: they widen exactly, and an
        // `<integer>` narrows to them only when it is in range.
        if expected == ValueKind::I64 && matches!(value.kind, ValueKind::I32 | ValueKind::U32) {
            return Ok(self.widen_integer(value, span));
        }
        if value.kind == ValueKind::Any
            && matches!(expected, ValueKind::I32 | ValueKind::U32)
            && let Some(class) = scalar_concrete_class(self.module, expected)
        {
            let type_error = self.coercion_error(class_expected(class), span);
            let integer = self.unbox(value, class, ValueKind::I64, type_error, span);
            let type_error = Box::new(TypeErrorSite {
                kind: TypeErrorKind::Range,
                expected: kind_expected(self.module, expected),
                ..*self.coercion_error(kind_expected(self.module, expected), span)
            });
            return Ok(self.narrow_integer(integer, expected, type_error, span));
        }
        // A callable comes out of its box untyped; a typed one is adapted,
        // so calls through it check what crossed.
        if value.kind == ValueKind::Any
            && let ValueKind::Closure(sig) = expected
            && let Some(class) = scalar_concrete_class(self.module, expected)
        {
            let type_error = self.coercion_error(class_expected(class), span);
            let callable = self.unbox(value, class, ValueKind::Closure(None), type_error, span);
            return match sig {
                Some(sig) => self.adapt(callable, sig, span),
                None => Ok(callable),
            };
        }
        if value.kind == ValueKind::Any
            && let Some(class) = scalar_concrete_class(self.module, expected)
        {
            let type_error = self.coercion_error(class_expected(class), span);
            return Ok(self.unbox(value, class, expected, type_error, span));
        }
        // A class object of a narrower bound already names a class within
        // the wider one; any other value, such as a dispatched argument a
        // method specialized only on `<class>`, is checked.
        if let (ValueKind::ClassObject(Some(actual)), ValueKind::ClassObject(Some(bound))) =
            (value.kind, expected)
            && self.module.is_same_or_subclass(actual, bound)
        {
            return Ok(Value {
                kind: expected,
                ..value
            });
        }
        if let ValueKind::ClassObject(Some(bound)) = expected
            && matches!(
                value.kind,
                ValueKind::Any | ValueKind::Object(_) | ValueKind::ClassObject(_)
            )
        {
            let type_error = self.coercion_error(class_object_expected(bound), span);
            let casted = self.alloc(expected);
            self.instructions.push(Instr::CastClassObject {
                dst: casted.reg,
                value: value.reg,
                input: value.kind,
                bound,
                type_error,
                span,
            });
            return Ok(casted);
        }
        if matches!(value.kind, ValueKind::Any | ValueKind::Object(None))
            && let ValueKind::Object(Some(class)) = expected
        {
            let type_error = self.coercion_error(class_expected(class), span);
            let casted = self.alloc(expected);
            self.instructions.push(Instr::CastObject {
                dst: casted.reg,
                value: value.reg,
                input: value.kind,
                class,
                type_error,
                span,
            });
            return Ok(casted);
        }
        Err(invalid_semantic(
            "semantic type checking allowed an invalid lowered coercion",
        ))
    }

    /// The `<type-error>` a check that coerces a value to what its context
    /// takes signals. Typing classifies no such check, so it is named by
    /// its span.
    pub(super) fn coercion_error(&self, expected: TypeObject, span: Span) -> Box<TypeErrorSite> {
        self.type_error(TypeErrorKind::Cast, expected, None, span)
    }

    pub(super) fn unbox(
        &mut self,
        value: Value,
        class: sem::ClassId,
        kind: ValueKind,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        let result = self.alloc(kind);
        self.instructions.push(Instr::UnboxValue {
            dst: result.reg,
            value: value.reg,
            class,
            kind,
            type_error,
            span,
        });
        result
    }

    /// Puts `value` in the kind it crosses a call through a callable value
    /// at ([`BOXED_WIRE`]): boxed.
    pub(super) fn wire_value(&mut self, value: Value, span: Span) -> Result<Value, LowerError> {
        self.box_any(value, span)
    }

    /// Takes `value`, an argument that crossed a callable value's boxed
    /// entry at its [`BOXED_WIRE`] kind, as a parameter of `kind` and
    /// `range`: the entry check of [`sem::EntryCheck`].
    ///
    /// A boxed `<object>` is unboxed to a number or boolean, or cast to a
    /// class or class object. A callable for a typed callable parameter is
    /// adapted to its signature ([`Self::adapt`]): this is where an untyped
    /// callable enters typed code. A value of another class or kind signals a
    /// `type-error.entry` at `site`, and an `<integer>` outside `range` or
    /// outside an `<i32>` or `<u32>` a `type-error.range`. A `use-value`
    /// replacement continues the check as any check's does: a number of the
    /// register's kind is taken as it is (and then range-checked), and an
    /// object or a limited integer is checked again.
    pub(super) fn unwire(
        &mut self,
        value: Value,
        kind: ValueKind,
        range: Option<IntRange>,
        site: &str,
        span: Span,
    ) -> Result<Value, LowerError> {
        let error = |kind: TypeErrorKind, expected: TypeObject| {
            type_error_site(kind, expected, String::from(site), span)
        };
        match (value.kind, kind) {
            (ValueKind::Any, ValueKind::Closure(sig)) => {
                let class = scalar_concrete_class(self.module, kind)
                    .ok_or_else(|| invalid_semantic("the <function> class is missing"))?;
                let callable = self.unbox(
                    value,
                    class,
                    ValueKind::Closure(None),
                    error(TypeErrorKind::Entry, kind_expected(self.module, kind)),
                    span,
                );
                // The host hands back an aggregate the tape knows only as
                // one, so the value opens as a slot's callable does.
                match sig {
                    Some(sig) => self.adapt(callable, sig, span),
                    None => Ok(callable),
                }
            }
            (ValueKind::Any, ValueKind::Any) => Ok(value),
            (
                ValueKind::Any,
                ValueKind::I64
                | ValueKind::F64
                | ValueKind::F32
                | ValueKind::Bool
                | ValueKind::Char
                | ValueKind::Position,
            ) => {
                let class = scalar_concrete_class(self.module, kind)
                    .ok_or_else(|| invalid_semantic("a number class is missing"))?;
                let expected = match range {
                    Some(range) if kind == ValueKind::I64 => range_expected(range),
                    _ => kind_expected(self.module, kind),
                };
                let unboxed = self.unbox(
                    value,
                    class,
                    kind,
                    error(TypeErrorKind::Entry, expected.clone()),
                    span,
                );
                let Some(range) = range.filter(|_| kind == ValueKind::I64) else {
                    return Ok(unboxed);
                };
                let type_error = error(TypeErrorKind::Range, expected);
                let checked = self
                    .code()
                    .range_check(unboxed.reg, range, type_error, span);
                self.next_reg = register_at(self.register_kinds.len());
                Ok(Value {
                    reg: checked,
                    ..unboxed
                })
            }
            (ValueKind::Any, ValueKind::I32 | ValueKind::U32) => {
                let class = scalar_concrete_class(self.module, kind)
                    .ok_or_else(|| invalid_semantic("the integer class is missing"))?;
                let integer = self.unbox(
                    value,
                    class,
                    ValueKind::I64,
                    error(TypeErrorKind::Entry, kind_expected(self.module, kind)),
                    span,
                );
                let type_error = error(TypeErrorKind::Range, kind_expected(self.module, kind));
                Ok(self.narrow_integer(integer, kind, type_error, span))
            }
            (ValueKind::Any, ValueKind::Object(Some(class))) => {
                let type_error = error(TypeErrorKind::Entry, class_expected(class));
                let casted = self.alloc(kind);
                self.instructions.push(Instr::CastObject {
                    dst: casted.reg,
                    value: value.reg,
                    input: value.kind,
                    class,
                    type_error,
                    span,
                });
                Ok(casted)
            }
            (ValueKind::Any, ValueKind::ClassObject(Some(bound))) => {
                let type_error = error(TypeErrorKind::Entry, class_object_expected(bound));
                let casted = self.alloc(kind);
                self.instructions.push(Instr::CastClassObject {
                    dst: casted.reg,
                    value: value.reg,
                    input: value.kind,
                    bound,
                    type_error,
                    span,
                });
                Ok(casted)
            }
            _ => Err(invalid_semantic(
                "a callable's parameter kind has no boxed callable ABI form",
            )),
        }
    }

    pub(super) fn box_any(&mut self, value: Value, span: Span) -> Result<Value, LowerError> {
        if value.kind == ValueKind::Any {
            return Ok(value);
        }
        // A refined local's scalar is the value its box holds.
        if let Some((_, boxed)) = self
            .unboxed_locals
            .iter()
            .rev()
            .find(|(unboxed, _)| *unboxed == value.reg)
        {
            return Ok(Value {
                reg: *boxed,
                kind: ValueKind::Any,
                ..value
            });
        }
        // A boxed `<i32>` or `<u32>` is the `<integer>` it is.
        let value = if matches!(value.kind, ValueKind::I32 | ValueKind::U32) {
            self.widen_integer(value, span)
        } else {
            value
        };
        if matches!(
            value.kind,
            ValueKind::U64 | ValueKind::Function(_) | ValueKind::Entry | ValueKind::Aggregate
        ) {
            return Err(invalid_semantic(
                "runtime metadata cannot be boxed as <object>",
            ));
        }
        let boxed = self.alloc(ValueKind::Any);
        self.instructions.push(Instr::BoxValue {
            dst: boxed.reg,
            src: value.reg,
            from: value.kind,
            span,
        });
        Ok(boxed)
    }

    /// Emits one `0xFD` instruction with a single operand.
    pub(super) fn num32_unary(
        &mut self,
        op: Num32UnaryOp,
        src: Reg,
        kind: ValueKind,
        span: Span,
    ) -> Value {
        let result = self.alloc(kind);
        self.instructions.push(Instr::Num32Unary {
            dst: result.reg,
            op,
            src,
            span,
        });
        result
    }

    /// Lowers `instance?(value, <i32>)`, `<u32>` or another limited integer
    /// type: whether the value is an `<integer>` in the type's range.
    pub(super) fn lower_limited_membership(
        &mut self,
        value: Value,
        range: IntRange,
        span: Span,
    ) -> Value {
        let const_bool = |this: &mut Self, value| {
            let result = this.alloc(ValueKind::Bool);
            this.instructions.push(Instr::ConstBool {
                dst: result.reg,
                value,
                span,
            });
            result
        };
        let const32 = |this: &mut Self, value| {
            let constant = this.alloc(match value {
                sem::Number32::I32(_) => ValueKind::I32,
                _ => ValueKind::U32,
            });
            this.instructions.push(Instr::Const32 {
                dst: constant.reg,
                value,
                span,
            });
            constant
        };
        match (value.kind, range.limited()) {
            (ValueKind::I32, _) if range.includes(IntRange::I32) => const_bool(self, true),
            (ValueKind::U32, _) if range.includes(IntRange::U32) => const_bool(self, true),
            (ValueKind::I32, Some(sem::LimitedInteger::U32)) => {
                let zero = const32(self, sem::Number32::I32(0));
                self.num32_binary(
                    Num32BinaryOp::I32Ge,
                    value.reg,
                    zero.reg,
                    ValueKind::Bool,
                    span,
                )
            }
            (ValueKind::U32, Some(sem::LimitedInteger::I32)) => {
                let max = const32(self, sem::Number32::U32(i32::MAX.cast_unsigned()));
                self.num32_binary(
                    Num32BinaryOp::U32Le,
                    value.reg,
                    max.reg,
                    ValueKind::Bool,
                    span,
                )
            }
            (ValueKind::I32 | ValueKind::U32, _) => {
                let integer = self.widen_integer(value, span);
                self.lower_integer_in_range(integer, range, span)
            }
            (ValueKind::I64, _) => self.lower_integer_in_range(value, range, span),
            (ValueKind::Any, _) => {
                // Test the class first: only an `<integer>` unboxes.
                let result = self.alloc(ValueKind::Bool);
                let is_integer = self.alloc(ValueKind::Bool);
                let integer_class = builtin_class(self.module, sem::BuiltinValueClass::Integer)
                    .unwrap_or(sem::ClassId(u32::MAX));
                self.instructions.push(Instr::InstanceOf {
                    dst: is_integer.reg,
                    value: value.reg,
                    input: value.kind,
                    class: integer_class,
                    span,
                });
                let [check, outside, done] = core::array::from_fn(|_| self.alloc_label());
                self.instructions.extend([
                    Instr::Branch {
                        cond: is_integer.reg,
                        then_label: check,
                        else_label: outside,
                        span,
                    },
                    Instr::Label { label: check },
                ]);
                // The `instance?` test just passed, so this cannot fail.
                let type_error = self.coercion_error(class_expected(integer_class), span);
                let integer = self.unbox(value, integer_class, ValueKind::I64, type_error, span);
                let inside = self.lower_integer_in_range(integer, range, span);
                self.instructions.extend([
                    Instr::Move {
                        dst: result.reg,
                        src: inside.reg,
                        span,
                    },
                    Instr::Jump { label: done, span },
                    Instr::Label { label: outside },
                    Instr::ConstBool {
                        dst: result.reg,
                        value: false,
                        span,
                    },
                    Instr::Jump { label: done, span },
                    Instr::Label { label: done },
                ]);
                result
            }
            // Floats and objects are never `<integer>`s.
            _ => const_bool(self, false),
        }
    }

    /// Tests whether an `<integer>` lies in a limited type's range: one
    /// comparison per bound, the second only when the first holds.
    pub(super) fn lower_integer_in_range(
        &mut self,
        value: Value,
        range: IntRange,
        span: Span,
    ) -> Value {
        let result = self.alloc(ValueKind::Bool);
        let done = self.alloc_label();
        let bounds = [
            range.min.map(|min| (min, sem::CompareOp::Ge)),
            range.max.map(|max| (max, sem::CompareOp::Le)),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if bounds.is_empty() {
            self.instructions.push(Instr::ConstBool {
                dst: result.reg,
                value: true,
                span,
            });
        }
        for (index, (bound, op)) in bounds.iter().copied().enumerate() {
            let constant = self.alloc(ValueKind::I64);
            self.instructions.extend([
                Instr::ConstI64 {
                    dst: constant.reg,
                    value: bound,
                    span,
                },
                Instr::I64Compare {
                    dst: result.reg,
                    op,
                    lhs: value.reg,
                    rhs: constant.reg,
                    span,
                },
            ]);
            if index + 1 < bounds.len() {
                let next = self.alloc_label();
                self.instructions.extend([
                    Instr::Branch {
                        cond: result.reg,
                        then_label: next,
                        else_label: done,
                        span,
                    },
                    Instr::Label { label: next },
                ]);
            }
        }
        self.instructions.extend([
            Instr::Jump { label: done, span },
            Instr::Label { label: done },
        ]);
        result
    }

    /// Checks that the `<integer>` `value` is in a limited type's `range`;
    /// see [`CodeBuffer::range_check`].
    pub(super) fn lower_range_check(
        &mut self,
        value: Value,
        range: IntRange,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        let checked = self.code().range_check(value.reg, range, type_error, span);
        self.next_reg = register_at(self.register_kinds.len());
        Value {
            reg: checked,
            kind: ValueKind::I64,
            reachable: true,
        }
    }

    /// Lowers a wrapping operator (`+%`, `-%`, `*%`) or a bitwise function
    /// (`logand`, `logior`, `logxor`, `shift-left`, `shift-right`); none of
    /// them can overflow.
    pub(super) fn lower_bit_operation(
        &mut self,
        op: sem::BinaryOp,
        kind: sem::NumericKind,
        lhs: Value,
        rhs: Reg,
        span: Span,
    ) -> Result<Value, LowerError> {
        use sem::BinaryOp as B;
        use sem::NumericKind as N;
        if kind == N::Integer {
            let op = match op {
                B::LogAnd => I64BitOp::And,
                B::LogIor => I64BitOp::Or,
                B::LogXor => I64BitOp::Xor,
                _ => {
                    return Err(invalid_semantic(
                        "`<integer>` has no wrapping or shift lowering",
                    ));
                }
            };
            let result = self.alloc(ValueKind::I64);
            self.instructions.push(Instr::I64Bitwise {
                dst: result.reg,
                op,
                lhs: lhs.reg,
                rhs,
                span,
            });
            return Ok(result);
        }
        let op = match (kind, op) {
            (N::I32, B::WrappingAdd) => Num32BinaryOp::I32Add,
            (N::I32, B::WrappingSub) => Num32BinaryOp::I32Sub,
            (N::I32, B::WrappingMul) => Num32BinaryOp::I32Mul,
            (N::I32, B::LogAnd) => Num32BinaryOp::I32And,
            (N::I32, B::LogIor) => Num32BinaryOp::I32Or,
            (N::I32, B::LogXor) => Num32BinaryOp::I32Xor,
            (N::I32, B::ShiftLeft) => Num32BinaryOp::I32Shl,
            (N::I32, B::ShiftRight) => Num32BinaryOp::I32Shr,
            (N::U32, B::WrappingAdd) => Num32BinaryOp::U32Add,
            (N::U32, B::WrappingSub) => Num32BinaryOp::U32Sub,
            (N::U32, B::WrappingMul) => Num32BinaryOp::U32Mul,
            (N::U32, B::LogAnd) => Num32BinaryOp::U32And,
            (N::U32, B::LogIor) => Num32BinaryOp::U32Or,
            (N::U32, B::LogXor) => Num32BinaryOp::U32Xor,
            (N::U32, B::ShiftLeft) => Num32BinaryOp::U32Shl,
            (N::U32, B::ShiftRight) => Num32BinaryOp::U32Shr,
            _ => {
                return Err(invalid_semantic(
                    "wrapping and bit operations need one fixed-width integer type",
                ));
            }
        };
        Ok(self.num32_binary(op, lhs.reg, rhs, lhs.kind, span))
    }

    /// Lowers a shift whose count is checked: unless the count is in
    /// 0..=31 it signals `type_error`, and a `use-value` restart supplies
    /// the shift's result. The tape masks counts with `& 31`; Loko never
    /// relies on that, so `shift-left(x, 32)` cannot quietly mean `x`.
    pub(super) fn lower_checked_shift(
        &mut self,
        op: sem::BinaryOp,
        kind: sem::NumericKind,
        lhs: Value,
        count: Reg,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Result<Value, LowerError> {
        // Reading an `i32` count as `u32` sends negative counts above 31, so
        // one unsigned comparison tests both bounds.
        let unsigned = if kind == sem::NumericKind::U32 {
            count
        } else {
            self.num32_unary(Num32UnaryOp::I32ToU32Wrap, count, ValueKind::U32, span)
                .reg
        };
        let bound = self.alloc(ValueKind::U32);
        self.instructions.push(Instr::Const32 {
            dst: bound.reg,
            value: sem::Number32::U32(32),
            span,
        });
        let in_range = self.num32_binary(
            Num32BinaryOp::U32Lt,
            unsigned,
            bound.reg,
            ValueKind::Bool,
            span,
        );
        let [outside, shift, done] = core::array::from_fn(|_| self.alloc_label());
        self.instructions.push(Instr::Branch {
            cond: in_range.reg,
            then_label: shift,
            else_label: outside,
            span,
        });
        self.instructions.push(Instr::Label { label: shift });
        let result = self.lower_bit_operation(op, kind, lhs, count, span)?;
        self.instructions.extend([
            Instr::Jump { label: done, span },
            Instr::Label { label: outside },
            Instr::SignalTypeError {
                dst: result.reg,
                values: vec![count],
                type_error,
                resume: done,
                span,
            },
            Instr::Label { label: done },
        ]);
        Ok(result)
    }

    /// Emits one `0xFD` instruction with two operands.
    pub(super) fn num32_binary(
        &mut self,
        op: Num32BinaryOp,
        lhs: Reg,
        rhs: Reg,
        kind: ValueKind,
        span: Span,
    ) -> Value {
        let result = self.alloc(kind);
        self.instructions.push(Instr::Num32Binary {
            dst: result.reg,
            op,
            lhs,
            rhs,
            span,
        });
        result
    }

    /// Lowers checked `<i32>` or `<u32>` arithmetic: the overflow-reporting
    /// instruction, then the same overflow signal as `<integer>`
    /// arithmetic, because a limited type promises its range.
    pub(super) fn lower_checked_num32_arith(
        &mut self,
        op: Num32CheckedOp,
        lhs: Value,
        rhs: Reg,
        operands: Vec<Reg>,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        let result = self.alloc(lhs.kind);
        let overflow = self.alloc(ValueKind::Bool);
        self.instructions.push(Instr::Num32Checked {
            dst: result.reg,
            overflow: overflow.reg,
            op,
            lhs: lhs.reg,
            rhs,
            span,
        });
        self.signal_if(overflow.reg, result.reg, operands, type_error, span);
        result
    }

    /// Emits the checked conversion `op` of `src`, returning the converted
    /// value and the register of its inexact flag.
    pub(super) fn convert_checked(
        &mut self,
        op: ConvertCheckedOp,
        src: Reg,
        span: Span,
    ) -> (Value, Reg) {
        let result = self.alloc(op.result_kind());
        let inexact = self.alloc(ValueKind::Bool);
        self.instructions.push(Instr::ConvertChecked {
            dst: result.reg,
            inexact: inexact.reg,
            op,
            src,
            span,
        });
        (result, inexact.reg)
    }

    /// Converts a number to `to`; `site` is the conversion's check site.
    ///
    /// Widening (`<i32>` or `<u32>` to `<integer>`, `<single-float>` to
    /// `<double-float>`) is exact. Integer to float rounds to nearest, ties
    /// to even, once. Binary64 to binary32 rounds the same way. Narrowing an
    /// integer signals a `<type-error>` unless the value is in range, and
    /// float to integer is exact: it signals unless the float is integral
    /// and in range, so rounding is always an explicit `round`/`floor`/...
    /// choice. A `use-value` restart supplies the converted value.
    pub(super) fn convert_number(
        &mut self,
        value: Value,
        to: sem::NumericKind,
        site: Option<sem::SiteId>,
        span: Span,
    ) -> Result<Value, LowerError> {
        use sem::NumericKind as N;
        let from = match value.kind {
            ValueKind::I64 => N::Integer,
            ValueKind::F64 => N::Float,
            ValueKind::I32 => N::I32,
            ValueKind::U32 => N::U32,
            ValueKind::F32 => N::SingleFloat,
            _ => return Err(invalid_semantic("conversion operand is not a number")),
        };
        let unary =
            |this: &mut Self, op, value: Value, kind| this.num32_unary(op, value.reg, kind, span);
        let range_error = |this: &Self, to: ValueKind| {
            this.type_error(
                TypeErrorKind::Range,
                kind_expected(this.module, to),
                site,
                span,
            )
        };
        Ok(match (from, to) {
            (from, to) if from == to => value,
            (N::I32 | N::U32, N::Integer) => self.widen_integer(value, span),
            (N::Integer, N::I32) => {
                let type_error = range_error(self, ValueKind::I32);
                self.narrow_integer(value, ValueKind::I32, type_error, span)
            }
            (N::Integer, N::U32) => {
                let type_error = range_error(self, ValueKind::U32);
                self.narrow_integer(value, ValueKind::U32, type_error, span)
            }
            (N::I32, N::U32) | (N::U32, N::I32) => {
                let to = if to == N::U32 {
                    ValueKind::U32
                } else {
                    ValueKind::I32
                };
                let type_error = range_error(self, to);
                self.change_sign(value, to, type_error, span)
            }
            (N::Integer, N::Float) => {
                let result = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::I64ToF64 {
                    dst: result.reg,
                    src: value.reg,
                    span,
                });
                result
            }
            (N::I32, N::Float) => unary(self, Num32UnaryOp::I32ToF64, value, ValueKind::F64),
            (N::U32, N::Float) => unary(self, Num32UnaryOp::U32ToF64, value, ValueKind::F64),
            (N::Integer, N::SingleFloat) => {
                unary(self, Num32UnaryOp::I64ToF32, value, ValueKind::F32)
            }
            (N::I32, N::SingleFloat) => unary(self, Num32UnaryOp::I32ToF32, value, ValueKind::F32),
            (N::U32, N::SingleFloat) => unary(self, Num32UnaryOp::U32ToF32, value, ValueKind::F32),
            (N::SingleFloat, N::Float) => {
                unary(self, Num32UnaryOp::F32ToF64, value, ValueKind::F64)
            }
            (N::Float, N::SingleFloat) => {
                unary(self, Num32UnaryOp::F64ToF32, value, ValueKind::F32)
            }
            (N::SingleFloat | N::Float, N::Integer | N::I32 | N::U32) => {
                let expected = match to {
                    N::I32 => ValueKind::I32,
                    N::U32 => ValueKind::U32,
                    _ => ValueKind::I64,
                };
                let type_error = range_error(self, expected);
                self.lower_exact_float_to_integer(value, to, type_error, span)
            }
            (from, to) => {
                return Err(invalid_semantic(&alloc::format!(
                    "no conversion from {} to {}",
                    from.type_name(),
                    to.type_name()
                )));
            }
        })
    }

    /// Converts an integer that typing proved is in `to`'s range, without the
    /// range check, or returns `None`, having emitted nothing, when the
    /// conversion has no check to drop.
    pub(super) fn convert_in_range(
        &mut self,
        value: Value,
        to: sem::NumericKind,
        span: Span,
    ) -> Option<Value> {
        use sem::NumericKind as N;
        let unary =
            |this: &mut Self, op, value: Value, kind| this.num32_unary(op, value.reg, kind, span);
        Some(match (value.kind, to) {
            (ValueKind::I64, N::I32) => {
                unary(self, Num32UnaryOp::I64ToI32Wrap, value, ValueKind::I32)
            }
            // The inexact flag is known clear, so it is left unread.
            (ValueKind::I64, N::U32) => {
                self.convert_checked(ConvertCheckedOp::I64ToU32Ovf, value.reg, span)
                    .0
            }
            (ValueKind::I32, N::U32) => {
                unary(self, Num32UnaryOp::I32ToU32Wrap, value, ValueKind::U32)
            }
            (ValueKind::U32, N::I32) => {
                unary(self, Num32UnaryOp::U32ToI32Wrap, value, ValueKind::I32)
            }
            _ => return None,
        })
    }

    /// Widens an `<i32>` or `<u32>` to the `<integer>` it is; exact.
    pub(super) fn widen_integer(&mut self, value: Value, span: Span) -> Value {
        let op = match value.kind {
            ValueKind::U32 => Num32UnaryOp::U32ToI64,
            _ => Num32UnaryOp::I32ToI64,
        };
        self.num32_unary(op, value.reg, ValueKind::I64, span)
    }

    /// Narrows an `<integer>` to `<i32>` or `<u32>`, signalling
    /// `type_error` unless the value is in the type's range.
    pub(super) fn narrow_integer(
        &mut self,
        value: Value,
        to: ValueKind,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        let op = if to == ValueKind::I32 {
            ConvertCheckedOp::I64ToI32Ovf
        } else {
            ConvertCheckedOp::I64ToU32Ovf
        };
        let (narrow, inexact) = self.convert_checked(op, value.reg, span);
        self.signal_if(inexact, narrow.reg, vec![value.reg], type_error, span);
        narrow
    }

    /// Converts between `<i32>` and `<u32>`, signalling `type_error` unless
    /// the value is in `to`'s range: non-negative either way.
    pub(super) fn change_sign(
        &mut self,
        value: Value,
        to: ValueKind,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        let op = if to == ValueKind::U32 {
            ConvertCheckedOp::I32ToU32Ovf
        } else {
            ConvertCheckedOp::U32ToI32Ovf
        };
        let (converted, inexact) = self.convert_checked(op, value.reg, span);
        self.signal_if(inexact, converted.reg, vec![value.reg], type_error, span);
        converted
    }

    pub(super) fn lower_float_call(
        &mut self,
        builtin: sem::FloatBuiltin,
        args: &[sem::Expr],
        span: Span,
    ) -> Result<Value, LowerError> {
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.lower_expr(arg)?);
        }
        if values
            .first()
            .is_some_and(|value| value.kind == ValueKind::F32)
        {
            return self.lower_single_float_call(builtin, &values, span);
        }
        let regs = values.iter().map(|value| value.reg).collect::<Vec<_>>();
        let operand = |index: usize| {
            regs.get(index)
                .copied()
                .ok_or_else(|| invalid_semantic("float builtin argument is missing"))
        };
        let binary = |op| -> Result<(F64BinaryOp, Reg, Reg), LowerError> {
            Ok((op, operand(0)?, operand(1)?))
        };
        let unary = match builtin {
            sem::FloatBuiltin::Abs => Some(F64UnaryOp::Abs),
            sem::FloatBuiltin::Floor => Some(F64UnaryOp::Floor),
            sem::FloatBuiltin::Ceiling => Some(F64UnaryOp::Ceil),
            sem::FloatBuiltin::Round => Some(F64UnaryOp::Nearest),
            sem::FloatBuiltin::Truncate => Some(F64UnaryOp::Trunc),
            sem::FloatBuiltin::Sqrt => Some(F64UnaryOp::Sqrt),
            sem::FloatBuiltin::Library(sem::FloatFunction::Exp) => Some(F64UnaryOp::Exp),
            sem::FloatBuiltin::Library(sem::FloatFunction::Log) => Some(F64UnaryOp::Ln),
            sem::FloatBuiltin::Library(sem::FloatFunction::Sin) => Some(F64UnaryOp::Sin),
            sem::FloatBuiltin::Library(sem::FloatFunction::Cos) => Some(F64UnaryOp::Cos),
            _ => None,
        };
        if let Some(op) = unary {
            let result = self.alloc(ValueKind::F64);
            self.instructions.push(Instr::F64Unary {
                dst: result.reg,
                op,
                src: operand(0)?,
                span,
            });
            return Ok(result);
        }
        let instr = match builtin {
            sem::FloatBuiltin::Abs
            | sem::FloatBuiltin::Floor
            | sem::FloatBuiltin::Ceiling
            | sem::FloatBuiltin::Round
            | sem::FloatBuiltin::Truncate
            | sem::FloatBuiltin::Sqrt
            | sem::FloatBuiltin::Library(
                sem::FloatFunction::Exp
                | sem::FloatFunction::Log
                | sem::FloatFunction::Sin
                | sem::FloatFunction::Cos,
            ) => {
                return Err(invalid_semantic(
                    "unary float builtin was not lowered inline",
                ));
            }
            sem::FloatBuiltin::Min => binary(F64BinaryOp::Min)?,
            sem::FloatBuiltin::Max => binary(F64BinaryOp::Max)?,
            sem::FloatBuiltin::Remainder => binary(F64BinaryOp::Rem)?,
            sem::FloatBuiltin::Library(sem::FloatFunction::Pow) => binary(F64BinaryOp::Pow)?,
            sem::FloatBuiltin::Library(sem::FloatFunction::Atan2) => binary(F64BinaryOp::Atan2)?,
            sem::FloatBuiltin::IsNan => {
                // NaN is the only value unequal to itself.
                let x = operand(0)?;
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::F64NotEqual {
                    dst: result.reg,
                    lhs: x,
                    rhs: x,
                    span,
                });
                return Ok(result);
            }
            sem::FloatBuiltin::IsFinite => {
                // `abs(x) < inf` is false exactly for infinities and NaN.
                let magnitude = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::F64Unary {
                    dst: magnitude.reg,
                    op: F64UnaryOp::Abs,
                    src: operand(0)?,
                    span,
                });
                let infinity = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::ConstF64 {
                    dst: infinity.reg,
                    value: sem::FloatBits::from_f64(f64::INFINITY),
                    span,
                });
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::F64Compare {
                    dst: result.reg,
                    op: sem::CompareOp::Lt,
                    lhs: magnitude.reg,
                    rhs: infinity.reg,
                    span,
                });
                return Ok(result);
            }
            sem::FloatBuiltin::Library(function) => {
                let result = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::FloatCall {
                    dst: result.reg,
                    function,
                    args: regs,
                    span,
                });
                return Ok(result);
            }
        };
        let (op, lhs, rhs) = instr;
        let result = self.alloc(ValueKind::F64);
        self.instructions.push(Instr::F64Binary {
            dst: result.reg,
            op,
            lhs,
            rhs,
            span,
        });
        Ok(result)
    }

    /// Lowers a float builtin on `<single-float>` arguments: inline `f32`
    /// instructions where the tape has them, and otherwise the binary64
    /// library function on exactly widened arguments, rounded once back.
    pub(super) fn lower_single_float_call(
        &mut self,
        builtin: sem::FloatBuiltin,
        args: &[Value],
        span: Span,
    ) -> Result<Value, LowerError> {
        let operand = |index: usize| {
            args.get(index)
                .map(|value| value.reg)
                .ok_or_else(|| invalid_semantic("float builtin argument is missing"))
        };
        let unary = |this: &mut Self, op| -> Result<Value, LowerError> {
            Ok(this.num32_unary(op, operand(0)?, ValueKind::F32, span))
        };
        let binary = |this: &mut Self, op| -> Result<Value, LowerError> {
            Ok(this.num32_binary(op, operand(0)?, operand(1)?, ValueKind::F32, span))
        };
        match builtin {
            sem::FloatBuiltin::Abs => unary(self, Num32UnaryOp::F32Abs),
            sem::FloatBuiltin::Floor => unary(self, Num32UnaryOp::F32Floor),
            sem::FloatBuiltin::Ceiling => unary(self, Num32UnaryOp::F32Ceil),
            sem::FloatBuiltin::Round => unary(self, Num32UnaryOp::F32Nearest),
            sem::FloatBuiltin::Truncate => unary(self, Num32UnaryOp::F32Trunc),
            sem::FloatBuiltin::Sqrt => unary(self, Num32UnaryOp::F32Sqrt),
            sem::FloatBuiltin::Min => binary(self, Num32BinaryOp::F32Min),
            sem::FloatBuiltin::Max => binary(self, Num32BinaryOp::F32Max),
            sem::FloatBuiltin::Remainder => binary(self, Num32BinaryOp::F32Rem),
            sem::FloatBuiltin::IsNan => {
                // NaN is the only value unequal to itself.
                let x = operand(0)?;
                Ok(self.num32_binary(Num32BinaryOp::F32Ne, x, x, ValueKind::Bool, span))
            }
            sem::FloatBuiltin::IsFinite => {
                // `abs(x) < inf` is false exactly for infinities and NaN.
                let magnitude = unary(self, Num32UnaryOp::F32Abs)?;
                let infinity = self.alloc(ValueKind::F32);
                self.instructions.push(Instr::Const32 {
                    dst: infinity.reg,
                    value: sem::Number32::F32(sem::SingleFloatBits::from_f32(f32::INFINITY)),
                    span,
                });
                Ok(self.num32_binary(
                    Num32BinaryOp::F32Lt,
                    magnitude.reg,
                    infinity.reg,
                    ValueKind::Bool,
                    span,
                ))
            }
            sem::FloatBuiltin::Library(sem::FloatFunction::Exp) => {
                unary(self, Num32UnaryOp::F32Exp)
            }
            sem::FloatBuiltin::Library(sem::FloatFunction::Log) => unary(self, Num32UnaryOp::F32Ln),
            sem::FloatBuiltin::Library(sem::FloatFunction::Sin) => {
                unary(self, Num32UnaryOp::F32Sin)
            }
            sem::FloatBuiltin::Library(sem::FloatFunction::Cos) => {
                unary(self, Num32UnaryOp::F32Cos)
            }
            sem::FloatBuiltin::Library(sem::FloatFunction::Pow) => {
                binary(self, Num32BinaryOp::F32Pow)
            }
            sem::FloatBuiltin::Library(sem::FloatFunction::Atan2) => {
                binary(self, Num32BinaryOp::F32Atan2)
            }
            sem::FloatBuiltin::Library(function) => {
                let wide = args
                    .iter()
                    .map(|arg| {
                        self.num32_unary(Num32UnaryOp::F32ToF64, arg.reg, ValueKind::F64, span)
                            .reg
                    })
                    .collect();
                let result = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::FloatCall {
                    dst: result.reg,
                    function,
                    args: wide,
                    span,
                });
                Ok(self.num32_unary(Num32UnaryOp::F64ToF32, result.reg, ValueKind::F32, span))
            }
        }
    }

    /// Lowers an exact float-to-integer conversion such as
    /// `as(<integer>, x)`, signalling `type_error` unless `x` is integral
    /// and in `to`'s range. A failure reports `x` as given, so a
    /// `<single-float>` reports itself rather than its widening.
    ///
    /// Binary32 converts to `<i32>` and `<u32>` directly; to `<integer>` it
    /// first widens to binary64, which is exact.
    pub(super) fn lower_exact_float_to_integer(
        &mut self,
        value: Value,
        to: sem::NumericKind,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        use sem::NumericKind as N;
        let single = value.kind == ValueKind::F32;
        let (operand, op) = match to {
            N::I32 if single => (value.reg, ConvertCheckedOp::F32ToI32Exact),
            N::U32 if single => (value.reg, ConvertCheckedOp::F32ToU32Exact),
            N::I32 => (value.reg, ConvertCheckedOp::F64ToI32Exact),
            N::U32 => (value.reg, ConvertCheckedOp::F64ToU32Exact),
            _ if single => {
                let wide =
                    self.num32_unary(Num32UnaryOp::F32ToF64, value.reg, ValueKind::F64, span);
                (wide.reg, ConvertCheckedOp::F64ToI64Exact)
            }
            _ => (value.reg, ConvertCheckedOp::F64ToI64Exact),
        };
        let (result, inexact) = self.convert_checked(op, operand, span);
        self.signal_if(inexact, result.reg, vec![value.reg], type_error, span);
        result
    }

    /// Lowers `integer op float` exactly, comparing mathematical values
    /// rather than the integer rounded to a float.
    ///
    /// NaN compares false. A float at or beyond `±2^63` lies outside every
    /// `i64`, so its sign decides. Otherwise the float's integral part `t`
    /// converts exactly; the integer is compared with `t`, and on a tie the
    /// sign of the exact fraction `x - t` decides. Each path leaves
    /// `sign(integer - float)` in one register, which `op` then tests
    /// against zero.
    pub(super) fn lower_exact_integer_float_compare(
        &mut self,
        op: sem::CompareOp,
        integer: Reg,
        float: Reg,
        span: Span,
    ) -> Value {
        let result = self.alloc(ValueKind::Bool);
        let sign = self.alloc(ValueKind::I64);
        let flag = self.alloc(ValueKind::Bool);
        let bound = self.alloc(ValueKind::F64);
        let [
            ordered,
            unordered,
            check_low,
            in_range,
            not_less,
            tie,
            not_above,
            less,
            greater,
            equal,
            decide,
            done,
        ] = core::array::from_fn(|_| self.alloc_label());

        let float_compare = |dst, op, lhs, rhs| Instr::F64Compare {
            dst,
            op,
            lhs,
            rhs,
            span,
        };
        let branch = |cond, then_label, else_label| Instr::Branch {
            cond,
            then_label,
            else_label,
            span,
        };
        let set_sign = |value| Instr::ConstI64 {
            dst: sign.reg,
            value,
            span,
        };
        let jump = |label| Instr::Jump { label, span };

        // NaN is the only float unequal to itself.
        self.instructions.extend([
            float_compare(flag.reg, sem::CompareOp::Eq, float, float),
            branch(flag.reg, ordered, unordered),
            Instr::Label { label: unordered },
            Instr::ConstBool {
                dst: result.reg,
                value: false,
                span,
            },
            jump(done),
            // At or above 2^63 the float exceeds every i64.
            Instr::Label { label: ordered },
            Instr::ConstF64 {
                dst: bound.reg,
                value: sem::FloatBits::from_f64(9_223_372_036_854_775_808.0),
                span,
            },
            float_compare(flag.reg, sem::CompareOp::Ge, float, bound.reg),
            branch(flag.reg, less, check_low),
            // Below -2^63 the float is less than every i64.
            Instr::Label { label: check_low },
            Instr::ConstF64 {
                dst: bound.reg,
                value: sem::FloatBits::from_f64(-9_223_372_036_854_775_808.0),
                span,
            },
            float_compare(flag.reg, sem::CompareOp::Lt, float, bound.reg),
            branch(flag.reg, greater, in_range),
        ]);

        // In range: compare with the integral part, then the fraction.
        let truncated = self.alloc(ValueKind::F64);
        let whole = self.alloc(ValueKind::I64);
        let fraction = self.alloc(ValueKind::F64);
        self.instructions.extend([
            Instr::Label { label: in_range },
            Instr::F64Unary {
                dst: truncated.reg,
                op: F64UnaryOp::Trunc,
                src: float,
                span,
            },
            Instr::F64ToI64 {
                dst: whole.reg,
                src: truncated.reg,
                span,
            },
            Instr::I64Compare {
                dst: flag.reg,
                op: sem::CompareOp::Lt,
                lhs: integer,
                rhs: whole.reg,
                span,
            },
            branch(flag.reg, less, not_less),
            Instr::Label { label: not_less },
            Instr::I64Compare {
                dst: flag.reg,
                op: sem::CompareOp::Gt,
                lhs: integer,
                rhs: whole.reg,
                span,
            },
            branch(flag.reg, greater, tie),
            Instr::Label { label: tie },
            Instr::F64Binary {
                dst: fraction.reg,
                op: F64BinaryOp::Sub,
                lhs: float,
                rhs: truncated.reg,
                span,
            },
            Instr::ConstF64 {
                dst: bound.reg,
                value: sem::FloatBits::from_f64(0.0),
                span,
            },
            float_compare(flag.reg, sem::CompareOp::Gt, fraction.reg, bound.reg),
            branch(flag.reg, less, not_above),
            Instr::Label { label: not_above },
            float_compare(flag.reg, sem::CompareOp::Lt, fraction.reg, bound.reg),
            branch(flag.reg, greater, equal),
            Instr::Label { label: less },
            set_sign(-1),
            jump(decide),
            Instr::Label { label: greater },
            set_sign(1),
            jump(decide),
            Instr::Label { label: equal },
            set_sign(0),
            jump(decide),
        ]);

        let zero = self.alloc(ValueKind::I64);
        self.instructions.extend([
            Instr::Label { label: decide },
            Instr::ConstI64 {
                dst: zero.reg,
                value: 0,
                span,
            },
            Instr::I64Compare {
                dst: result.reg,
                op,
                lhs: sign.reg,
                rhs: zero.reg,
                span,
            },
            jump(done),
            Instr::Label { label: done },
        ]);
        result
    }

    /// Lowers `base ^ exponent` computing in `kind`. A float power is the
    /// `pow` library function, a `<single-float>` one through binary64
    /// rounded once back. An `<integer>` power is exact: a negative
    /// exponent signals `type-error.range` (`limited(<integer>, min: 0)`)
    /// and a power outside `i64` signals `type-error.overflow`, as `*`
    /// does; a `use-value` restart supplies the power either way. Where
    /// typing proved `site`, the exponent is known not to be negative and
    /// the power to fit, so neither check is emitted.
    pub(super) fn lower_power(
        &mut self,
        kind: sem::NumericKind,
        base: Value,
        exponent: Value,
        unchecked: Option<sem::SiteId>,
        site: Option<sem::SiteId>,
        span: Span,
    ) -> Result<Value, LowerError> {
        let pow = sem::FloatBuiltin::Library(sem::FloatFunction::Pow);
        match kind {
            sem::NumericKind::Float => {
                let result = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::F64Binary {
                    dst: result.reg,
                    op: F64BinaryOp::Pow,
                    lhs: base.reg,
                    rhs: exponent.reg,
                    span,
                });
                return Ok(result);
            }
            sem::NumericKind::SingleFloat => {
                return self.lower_single_float_call(pow, &[base, exponent], span);
            }
            sem::NumericKind::Integer => {}
            sem::NumericKind::I32 | sem::NumericKind::U32 => {
                return Err(invalid_semantic(
                    "a power of integers computes as <integer>",
                ));
            }
        }
        let result = self.alloc(ValueKind::I64);
        let overflow = self.alloc(ValueKind::Bool);
        let power = Instr::IntegerPower {
            dst: result.reg,
            overflow: overflow.reg,
            base: base.reg,
            exponent: exponent.reg,
            span,
        };
        if let Some(site) = unchecked {
            self.record(site, CheckCodegen::Specialized);
            self.instructions.push(power);
            return Ok(result);
        }
        let zero = self.alloc(ValueKind::I64);
        let negative = self.alloc(ValueKind::Bool);
        let [outside, compute, signal, done] = core::array::from_fn(|_| self.alloc_label());
        let range_error = self.type_error(
            TypeErrorKind::Range,
            range_expected(IntRange {
                min: Some(0),
                max: None,
            }),
            site,
            span,
        );
        let overflow_error = self.overflow_error(ValueKind::I64, site, span);
        self.instructions.extend([
            Instr::ConstI64 {
                dst: zero.reg,
                value: 0,
                span,
            },
            Instr::I64Compare {
                dst: negative.reg,
                op: sem::CompareOp::Lt,
                lhs: exponent.reg,
                rhs: zero.reg,
                span,
            },
            Instr::Branch {
                cond: negative.reg,
                then_label: outside,
                else_label: compute,
                span,
            },
            Instr::Label { label: outside },
            Instr::SignalTypeError {
                dst: result.reg,
                values: vec![exponent.reg],
                type_error: range_error,
                resume: done,
                span,
            },
            Instr::Label { label: compute },
            power,
            Instr::Branch {
                cond: overflow.reg,
                then_label: signal,
                else_label: done,
                span,
            },
            Instr::Label { label: signal },
            Instr::SignalTypeError {
                dst: result.reg,
                values: vec![base.reg, exponent.reg],
                type_error: overflow_error,
                resume: done,
                span,
            },
            Instr::Label { label: done },
        ]);
        Ok(result)
    }

    /// Lowers fixnum `lhs op rhs`: the overflow-reporting tape instruction,
    /// then [`Self::signal_if`], reporting `operands`.
    pub(super) fn lower_checked_integer_arith(
        &mut self,
        op: I64ArithOp,
        lhs: Reg,
        rhs: Reg,
        operands: Vec<Reg>,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Value {
        let result = self.alloc(ValueKind::I64);
        let overflow = self.alloc(ValueKind::Bool);
        self.instructions.push(Instr::I64Binary {
            dst: result.reg,
            overflow: overflow.reg,
            op,
            lhs,
            rhs,
            span,
        });
        self.signal_if(overflow.reg, result.reg, operands, type_error, span);
        result
    }

    /// Lowers `<integer>` arithmetic typing proved cannot overflow `i64`.
    pub(super) fn lower_unchecked_integer_arith(
        &mut self,
        op: I64ArithOp,
        lhs: Reg,
        rhs: Reg,
        span: Span,
    ) -> Value {
        let result = self.alloc(ValueKind::I64);
        self.instructions.push(Instr::I64Unchecked {
            dst: result.reg,
            op,
            lhs,
            rhs,
            span,
        });
        result
    }

    /// Checks that the boxed `value` is an instance of `union`, a union or
    /// singleton type: it tests each member in turn and, when none takes
    /// the value, signals `type_error`, whose `use-value` replacement it
    /// tests again. Returns the checked value.
    pub(super) fn check_union(
        &mut self,
        value: Value,
        union: &TypeObject,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Result<Value, LowerError> {
        let members = match union {
            TypeObject::Union(members) => members.as_slice(),
            member => core::slice::from_ref(member),
        };
        let checked = self.alloc(ValueKind::Any);
        self.instructions.push(Instr::Move {
            dst: checked.reg,
            src: value.reg,
            span,
        });
        let check = self.alloc_label();
        let done = self.alloc_label();
        self.instructions.push(Instr::Jump { label: check, span });
        self.instructions.push(Instr::Label { label: check });
        for member in members {
            let test = self.union_member_test(checked, member, span)?;
            let next = self.alloc_label();
            self.instructions.push(Instr::Branch {
                cond: test.reg,
                then_label: done,
                else_label: next,
                span,
            });
            self.instructions.push(Instr::Label { label: next });
        }
        self.instructions.push(Instr::SignalTypeError {
            dst: checked.reg,
            values: vec![checked.reg],
            type_error,
            resume: check,
            span,
        });
        self.instructions.push(Instr::Label { label: done });
        Ok(checked)
    }

    /// Whether the boxed `value` is an instance of `member`, one member of
    /// a union: a class, a limited integer type or a singleton.
    pub(super) fn union_member_test(
        &mut self,
        value: Value,
        member: &TypeObject,
        span: Span,
    ) -> Result<Value, LowerError> {
        Ok(match member {
            TypeObject::Class(class) => {
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::InstanceOf {
                    dst: result.reg,
                    value: value.reg,
                    input: value.kind,
                    class: *class,
                    span,
                });
                result
            }
            TypeObject::LimitedInteger { range, .. } => {
                self.lower_limited_membership(value, *range, span)
            }
            TypeObject::Singleton(SingletonValue::Integer(integer)) => {
                self.lower_limited_membership(value, IntRange::singleton(*integer), span)
            }
            TypeObject::Singleton(SingletonValue::Boolean(boolean)) => {
                let constant = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::ConstBool {
                    dst: constant.reg,
                    value: *boolean,
                    span,
                });
                let constant = self.box_any(constant, span)?;
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::Identical {
                    dst: result.reg,
                    lhs: value.reg,
                    rhs: constant.reg,
                    by_handle: false,
                    span,
                });
                result
            }
            TypeObject::Subclass(_) | TypeObject::Union(_) => {
                return Err(invalid_semantic(
                    "a union's members are classes, limited types and singletons",
                ));
            }
        })
    }

    /// Branches on `failed`: when it holds, signals `type_error` for
    /// `values`, whose `use-value` restart supplies `result`; otherwise on
    /// to the code that follows.
    ///
    /// This is the single failure target for overflowing integer arithmetic
    /// and for inexact conversions. Bignum promotion will replace it for
    /// `<integer>` arithmetic, whose results then always fit.
    pub(super) fn signal_if(
        &mut self,
        failed: Reg,
        result: Reg,
        values: Vec<Reg>,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) {
        let signal = self.alloc_label();
        let done = self.alloc_label();
        self.instructions.extend([
            Instr::Branch {
                cond: failed,
                then_label: signal,
                else_label: done,
                span,
            },
            Instr::Label { label: signal },
            Instr::SignalTypeError {
                dst: result,
                values,
                type_error,
                resume: done,
                span,
            },
            Instr::Label { label: done },
        ]);
    }

    /// The `<type-error>` integer arithmetic whose result has kind `kind`
    /// signals when it overflows.
    pub(super) fn overflow_error(
        &self,
        kind: ValueKind,
        site: Option<sem::SiteId>,
        span: Span,
    ) -> Box<TypeErrorSite> {
        self.type_error(
            TypeErrorKind::Overflow,
            kind_expected(self.module, kind),
            site,
            span,
        )
    }
}

/// Returns the `0xFD` comparison of `op` on operands of a 32-bit `kind`.
pub(super) const fn num32_compare(kind: sem::NumericKind, op: sem::CompareOp) -> Num32BinaryOp {
    use sem::CompareOp as C;
    match (kind, op) {
        (sem::NumericKind::I32, C::Eq) => Num32BinaryOp::I32Eq,
        (sem::NumericKind::I32, C::Lt) => Num32BinaryOp::I32Lt,
        (sem::NumericKind::I32, C::Le) => Num32BinaryOp::I32Le,
        (sem::NumericKind::I32, C::Gt) => Num32BinaryOp::I32Gt,
        (sem::NumericKind::I32, C::Ge) => Num32BinaryOp::I32Ge,
        (sem::NumericKind::U32, C::Eq) => Num32BinaryOp::U32Eq,
        (sem::NumericKind::U32, C::Lt) => Num32BinaryOp::U32Lt,
        (sem::NumericKind::U32, C::Le) => Num32BinaryOp::U32Le,
        (sem::NumericKind::U32, C::Gt) => Num32BinaryOp::U32Gt,
        (sem::NumericKind::U32, C::Ge) => Num32BinaryOp::U32Ge,
        (_, C::Eq) => Num32BinaryOp::F32Eq,
        (_, C::Lt) => Num32BinaryOp::F32Lt,
        (_, C::Le) => Num32BinaryOp::F32Le,
        (_, C::Gt) => Num32BinaryOp::F32Gt,
        (_, C::Ge) => Num32BinaryOp::F32Ge,
    }
}

/// Returns whether `kind` is an unboxed number, boolean or callable, whose
/// class is known statically: a callable is a `<function>`.
pub(super) const fn is_unboxed(kind: ValueKind) -> bool {
    matches!(
        kind,
        ValueKind::Bool | ValueKind::Char | ValueKind::Position | ValueKind::Closure(_)
    ) || is_unboxed_number(kind)
}

/// Returns whether `kind` is an unboxed number, whose class is known
/// statically.
pub(super) const fn is_unboxed_number(kind: ValueKind) -> bool {
    matches!(
        kind,
        ValueKind::I64 | ValueKind::F64 | ValueKind::I32 | ValueKind::U32 | ValueKind::F32
    )
}

/// Returns the unboxed kind whose values `class` describes: `i64` for
/// `<integer>`, `f64` for `<double-float>`, `f32` for `<single-float>`,
/// `bool` for `<boolean>` and an untyped callable for `<function>`.
pub(super) fn scalar_kind_for_class(
    module: &sem::Module,
    class: sem::ClassId,
) -> Option<ValueKind> {
    match module.classes.get(class.0 as usize)?.origin {
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::Integer,
        } => Some(ValueKind::I64),
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::DoubleFloat,
        } => Some(ValueKind::F64),
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::SingleFloat,
        } => Some(ValueKind::F32),
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::Boolean,
        } => Some(ValueKind::Bool),
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::Character,
        } => Some(ValueKind::Char),
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::StringPosition,
        } => Some(ValueKind::Position),
        sem::ClassOrigin::BuiltinValue {
            kind: sem::BuiltinValueClass::Function,
        } => Some(ValueKind::Closure(None)),
        _ => None,
    }
}

/// Returns the concrete built-in class of the unboxed kind `kind`.
///
/// `<i32>` and `<u32>` values are `<integer>`s, and callables `<function>`s.
pub(super) fn scalar_concrete_class(module: &sem::Module, kind: ValueKind) -> Option<sem::ClassId> {
    match kind {
        ValueKind::I64 | ValueKind::I32 | ValueKind::U32 => {
            builtin_class(module, sem::BuiltinValueClass::Integer)
        }
        ValueKind::F64 => builtin_class(module, sem::BuiltinValueClass::DoubleFloat),
        ValueKind::F32 => builtin_class(module, sem::BuiltinValueClass::SingleFloat),
        ValueKind::Bool => builtin_class(module, sem::BuiltinValueClass::Boolean),
        ValueKind::Char => builtin_class(module, sem::BuiltinValueClass::Character),
        ValueKind::Position => builtin_class(module, sem::BuiltinValueClass::StringPosition),
        ValueKind::Closure(_) => builtin_class(module, sem::BuiltinValueClass::Function),
        _ => None,
    }
}

/// Returns whether every value of the unboxed scalar category `kind` is an
/// instance of `class`: the scalar's concrete class (`<integer>` for `i64`,
/// `<double-float>` for `f64`) or one of its superclasses, such as
/// `<rational>` or `<float>`, `<real>`, `<number>`, and `<object>`;
/// `<boolean>` for `bool` and `<function>` for a callable.
pub(super) fn is_scalar_value_class(
    module: &sem::Module,
    kind: ValueKind,
    class: sem::ClassId,
) -> bool {
    let concrete = match kind {
        ValueKind::I64 | ValueKind::I32 | ValueKind::U32 => sem::BuiltinValueClass::Integer,
        ValueKind::F64 => sem::BuiltinValueClass::DoubleFloat,
        ValueKind::F32 => sem::BuiltinValueClass::SingleFloat,
        ValueKind::Bool => sem::BuiltinValueClass::Boolean,
        ValueKind::Char => sem::BuiltinValueClass::Character,
        ValueKind::Position => sem::BuiltinValueClass::StringPosition,
        ValueKind::Closure(_) => sem::BuiltinValueClass::Function,
        _ => return false,
    };
    builtin_class(module, concrete).is_some_and(|actual| module.is_same_or_subclass(actual, class))
}

/// Copies a numeric method's body (see [`sem::MethodOrigin::Numeric`]) with
/// every span set to `span`, or returns `None` when it holds anything the
/// promotion rules do not build.
pub(super) fn respan_numeric_body(expr: &sem::Expr, span: Span) -> Option<sem::Expr> {
    let operand = |expr: &sem::Expr| respan_numeric_body(expr, span).map(Box::new);
    Some(match expr {
        sem::Expr::Local {
            local,
            result_kind,
            callable_signature,
            ..
        } => sem::Expr::Local {
            local: *local,
            result_kind: *result_kind,
            callable_signature: callable_signature.clone(),
            span,
        },
        sem::Expr::Convert {
            to,
            value,
            site,
            explicit,
            ..
        } => sem::Expr::Convert {
            to: *to,
            value: operand(value)?,
            site: *site,
            explicit: *explicit,
            span,
        },
        sem::Expr::Binary {
            op,
            kind,
            lhs,
            rhs,
            site,
            ..
        } => sem::Expr::Binary {
            op: *op,
            kind: *kind,
            lhs: operand(lhs)?,
            rhs: operand(rhs)?,
            site: *site,
            span,
        },
        sem::Expr::Negate {
            kind, value, site, ..
        } => sem::Expr::Negate {
            kind: *kind,
            value: operand(value)?,
            site: *site,
            span,
        },
        sem::Expr::Compare {
            op, kind, lhs, rhs, ..
        } => sem::Expr::Compare {
            op: *op,
            kind: *kind,
            lhs: operand(lhs)?,
            rhs: operand(rhs)?,
            span,
        },
        sem::Expr::MixedCompare {
            op,
            lhs_kind,
            lhs,
            rhs,
            ..
        } => sem::Expr::MixedCompare {
            op: *op,
            lhs_kind: *lhs_kind,
            lhs: operand(lhs)?,
            rhs: operand(rhs)?,
            span,
        },
        _ => return None,
    })
}
