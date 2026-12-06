//! Intrinsics, text, collections, metaobjects, and condition-handling lowering.

use alloc::boxed::Box;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use execution_tape::program::Reg;

use crate::sem;
use crate::syntax::Span;
use interloko_model::condition::TypeErrorKind;
use interloko_model::type_object::TypeObject;
use interloko_model::types::IntRange;
use interloko_runtime::control::{RestartDescriptor, RestartParameter, TypeErrorSite};

use super::*;

impl<'module> BodyLowering<'module> {
    /// Lowers `make` on a class value: evaluates the class and the init
    /// arguments once, then tests the value against each candidate class in
    /// turn and allocates the one it names, completing its fields with that
    /// class's defaults. A value naming no candidate, or a candidate that
    /// needs an init keyword the call does not pass, traps.
    pub(super) fn lower_make_runtime_class(
        &mut self,
        class: &sem::Expr,
        bound: sem::ClassId,
        init_args: &[sem::InitArg],
        candidates: &[sem::MakeCandidate],
        span: Span,
    ) -> Result<Value, LowerError> {
        let class_value = self.lower_expr(class)?;
        let bound_info = self
            .module
            .classes
            .get(bound.0 as usize)
            .ok_or_else(|| invalid_semantic("class id is out of range"))?;
        let mut explicit = Vec::with_capacity(init_args.len());
        for arg in init_args {
            let slot = bound_info
                .effective_slots
                .get(arg.slot.0 as usize)
                .ok_or_else(|| invalid_semantic("init argument slot is out of range"))?;
            let value = self.lower_expr(&arg.value)?;
            explicit.push((arg.slot, self.field_value(slot.kind, value, arg.span)?));
        }
        let class_id = self.alloc(ValueKind::U64);
        self.instructions.push(Instr::RuntimeCall {
            dst: class_id.reg,
            op: RuntimeOp::ClassMetaId,
            args: vec![class_value.reg],
            kind: ValueKind::U64,
            span,
        });
        let result = self.alloc(ValueKind::Object(Some(bound)));
        let done = self.alloc_label();
        for candidate in candidates {
            let candidate_id = self.alloc(ValueKind::U64);
            self.instructions.push(Instr::ConstU64 {
                dst: candidate_id.reg,
                value: u64::from(candidate.class.0),
                span,
            });
            let names_candidate = self.alloc(ValueKind::Bool);
            self.instructions.push(Instr::EqU64 {
                dst: names_candidate.reg,
                lhs: class_id.reg,
                rhs: candidate_id.reg,
                span,
            });
            let chosen = self.alloc_label();
            let next = self.alloc_label();
            self.instructions.push(Instr::Branch {
                cond: names_candidate.reg,
                then_label: chosen,
                else_label: next,
                span,
            });
            self.instructions.push(Instr::Label { label: chosen });
            if candidate.missing_keyword.is_some() {
                self.instructions.push(Instr::Trap {
                    trap: LokoTrap::MakeMissingInitKeyword,
                    span,
                });
            } else {
                let object = self.lower_make_candidate(candidate, &explicit, span)?;
                self.instructions.push(Instr::Move {
                    dst: result.reg,
                    src: object.reg,
                    span,
                });
                self.instructions.push(Instr::Jump { label: done, span });
            }
            self.instructions.push(Instr::Label { label: next });
        }
        self.instructions.push(Instr::Trap {
            trap: LokoTrap::MakeClassOutsideBound,
            span,
        });
        self.instructions.push(Instr::Label { label: done });
        Ok(result)
    }

    /// Allocates one candidate of a `make` on a class value, taking explicit
    /// fields from the already evaluated init arguments.
    pub(super) fn lower_make_candidate(
        &mut self,
        candidate: &sem::MakeCandidate,
        explicit: &[(sem::SlotId, Value)],
        span: Span,
    ) -> Result<Value, LowerError> {
        let class_info = self
            .module
            .classes
            .get(candidate.class.0 as usize)
            .ok_or_else(|| invalid_semantic("class id is out of range"))?;
        let mut field_regs = Vec::with_capacity(class_info.initialization_plan.steps.len());
        for step in &class_info.initialization_plan.steps {
            if let Some((_, value)) = explicit.iter().find(|(slot, _)| *slot == step.slot) {
                field_regs.push(value.reg);
                continue;
            }
            let slot = class_info
                .effective_slots
                .get(step.slot.0 as usize)
                .ok_or_else(|| invalid_semantic("initialization slot is out of range"))?;
            let Some(field) = candidate
                .defaults
                .iter()
                .find(|field| field.slot == step.slot)
            else {
                return Err(invalid_semantic("missing object field"));
            };
            let value = self.lower_expr(&field.value)?;
            field_regs.push(self.field_value(slot.kind, value, field.span)?.reg);
        }
        let object = self.alloc(ValueKind::Object(Some(candidate.class)));
        self.instructions.push(Instr::MakeObject {
            dst: object.reg,
            class: candidate.class,
            fields: field_regs,
            span,
        });
        Ok(object)
    }

    /// Adapts a field value to its slot's register kind: boxed for an
    /// `<object>` slot, widened for a limited integer in an `<integer>` slot.
    pub(super) fn field_value(
        &mut self,
        slot_kind: sem::ValueKind,
        value: Value,
        span: Span,
    ) -> Result<Value, LowerError> {
        // A union slot holds a boxed `<object>`, as an `<object>` one does.
        Ok(
            if matches!(slot_kind, sem::ValueKind::Any | sem::ValueKind::Union(_)) {
                self.box_any(value, span)?
            } else if slot_kind == sem::ValueKind::I64
                && matches!(value.kind, ValueKind::I32 | ValueKind::U32)
            {
                self.widen_integer(value, span)
            } else {
                value
            },
        )
    }

    pub(super) fn lower_class_meta_object(
        &mut self,
        class: sem::ClassId,
        span: Span,
    ) -> Result<Value, LowerError> {
        let result = self.alloc(ValueKind::ClassObject(Some(class)));
        self.emit_class_meta_object(result.reg, class, span);
        Ok(result)
    }

    /// Builds the `<limited-integer>` type object `object` from constants.
    pub(super) fn lower_type_object(
        &mut self,
        object: TypeObject,
        class: sem::ClassId,
        span: Span,
    ) -> Result<Value, LowerError> {
        let TypeObject::LimitedInteger { range, named } = object else {
            return Err(invalid_semantic(
                "only limited integer types are written as type objects",
            ));
        };
        let mut args = Vec::with_capacity(5);
        for bound in [range.min, range.max] {
            let present = self.alloc(ValueKind::Bool);
            self.instructions.push(Instr::ConstBool {
                dst: present.reg,
                value: bound.is_some(),
                span,
            });
            let value = self.alloc(ValueKind::I64);
            self.instructions.push(Instr::ConstI64 {
                dst: value.reg,
                value: bound.unwrap_or(0),
                span,
            });
            args.extend([present.reg, value.reg]);
        }
        let named_index = named
            .and_then(|named| {
                sem::LimitedInteger::ALL
                    .iter()
                    .position(|kind| *kind == named)
            })
            .map_or(0, |index| index + 1);
        let named = self.alloc(ValueKind::U64);
        self.instructions.push(Instr::ConstU64 {
            dst: named.reg,
            value: u64::try_from(named_index).unwrap_or(0),
            span,
        });
        args.push(named.reg);
        let result = self.alloc(ValueKind::Object(Some(class)));
        self.instructions.push(Instr::RuntimeCall {
            dst: result.reg,
            op: RuntimeOp::LimitedIntegerType,
            args,
            kind: result.kind,
            span,
        });
        Ok(result)
    }

    pub(super) fn emit_class_meta_object(&mut self, dst: Reg, class: sem::ClassId, span: Span) {
        let class_id = self.alloc(ValueKind::U64);
        self.instructions.push(Instr::ConstU64 {
            dst: class_id.reg,
            value: u64::from(class.0),
            span,
        });
        self.instructions.push(Instr::RuntimeCall {
            dst,
            op: RuntimeOp::ClassMetaObject,
            args: vec![class_id.reg],
            kind: ValueKind::ClassObject(Some(class)),
            span,
        });
    }

    pub(super) fn lower_generic_meta_object(
        &mut self,
        generic: sem::GenericFunctionId,
        span: Span,
    ) -> Result<Value, LowerError> {
        let generic_id = self.alloc(ValueKind::U64);
        let result = self.alloc(ValueKind::GenericFunctionObject(Some(generic)));
        self.instructions.push(Instr::ConstU64 {
            dst: generic_id.reg,
            value: u64::from(generic.0),
            span,
        });
        self.instructions.push(Instr::RuntimeCall {
            dst: result.reg,
            op: RuntimeOp::GenericMetaObject,
            args: vec![generic_id.reg],
            kind: result.kind,
            span,
        });
        Ok(result)
    }

    pub(super) fn lower_intrinsic_call(
        &mut self,
        intrinsic: sem::Intrinsic,
        args: &[sem::Expr],
        result_kind: sem::ValueKind,
        span: Span,
    ) -> Result<Value, LowerError> {
        match intrinsic {
            sem::Intrinsic::VectorElement | sem::Intrinsic::VectorElementSetter => {
                return self.lower_vector_access(intrinsic, args, span);
            }
            sem::Intrinsic::TableElement => return self.lower_table_element(args, span),
            sem::Intrinsic::TableNextPosition
            | sem::Intrinsic::TablePositionValue
            | sem::Intrinsic::TablePositionKey => {
                return self.lower_table_iteration(intrinsic, args, span);
            }
            sem::Intrinsic::MakeVector | sem::Intrinsic::MakeStretchyVector => {
                return self.lower_make_vector(intrinsic, args, result_kind, span);
            }
            sem::Intrinsic::Text(function) => return self.lower_text_call(function, args, span),
            sem::Intrinsic::StringStep => return self.lower_string_step(args, span),
            sem::Intrinsic::CharCompare(op) => {
                let [lhs, rhs] = args else {
                    return Err(invalid_semantic(
                        "a character comparison takes two operands",
                    ));
                };
                let lhs = self.lower_expr(lhs)?;
                let rhs = self.lower_expr(rhs)?;
                if lhs.kind != ValueKind::Char || rhs.kind != ValueKind::Char {
                    return Err(invalid_semantic("a character comparison takes characters"));
                }
                // A scalar value orders as its `u32` does.
                let op = num32_compare(sem::NumericKind::U32, op);
                return Ok(self.num32_binary(op, lhs.reg, rhs.reg, ValueKind::Bool, span));
            }
            sem::Intrinsic::PositionCompare(op) => {
                let [lhs, rhs] = args else {
                    return Err(invalid_semantic("a position comparison takes two operands"));
                };
                let lhs = self.lower_expr(lhs)?;
                let rhs = self.lower_expr(rhs)?;
                if lhs.kind != ValueKind::Position || rhs.kind != ValueKind::Position {
                    return Err(invalid_semantic("a position comparison takes positions"));
                }
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::I64Compare {
                    dst: result.reg,
                    op,
                    lhs: lhs.reg,
                    rhs: rhs.reg,
                    span,
                });
                return Ok(result);
            }
            sem::Intrinsic::IntegerDivision(function) => {
                let mut regs = Vec::with_capacity(args.len());
                for arg in args {
                    let mut value = self.lower_expr(arg)?;
                    if matches!(value.kind, ValueKind::I32 | ValueKind::U32) {
                        value = self.widen_integer(value, arg.span());
                    }
                    if value.kind != ValueKind::I64 {
                        return Err(invalid_semantic("an integer division takes integers"));
                    }
                    regs.push(value.reg);
                }
                let result = self.alloc(ValueKind::I64);
                self.instructions.push(Instr::IntegerCall {
                    dst: result.reg,
                    function,
                    args: regs,
                    span,
                });
                return Ok(result);
            }
            sem::Intrinsic::PositionToInteger => {
                let [value] = args else {
                    return Err(invalid_semantic("byte-offset takes one operand"));
                };
                let value = self.lower_expr(value)?;
                if value.kind != ValueKind::Position {
                    return Err(invalid_semantic("byte-offset takes a position"));
                }
                // The offset is the register's value.
                let result = self.alloc(ValueKind::I64);
                self.instructions.push(Instr::Move {
                    dst: result.reg,
                    src: value.reg,
                    span,
                });
                return Ok(result);
            }
            sem::Intrinsic::CharToInteger => {
                let [value] = args else {
                    return Err(invalid_semantic("as(<integer>, c) takes one operand"));
                };
                let value = self.lower_expr(value)?;
                if value.kind != ValueKind::Char {
                    return Err(invalid_semantic("as(<integer>, c) takes a character"));
                }
                let result = self.alloc(ValueKind::I64);
                self.instructions.push(Instr::Num32Unary {
                    dst: result.reg,
                    op: Num32UnaryOp::U32ToI64,
                    src: value.reg,
                    span,
                });
                return Ok(result);
            }
            _ => {}
        }
        let mut op = runtime_op_for_intrinsic(intrinsic)
            .ok_or_else(|| invalid_semantic("intrinsic has no runtime operation"))?;
        let mut regs = Vec::with_capacity(args.len());
        for (index, arg) in args.iter().enumerate() {
            let value = self.lower_expr(arg)?;
            let value = if runtime_op_arg_is_any(op, index) {
                self.box_any(value, arg.span())?
            } else if matches!(value.kind, ValueKind::I32 | ValueKind::U32) {
                // Integer arguments are `<integer>`s.
                self.widen_integer(value, arg.span())
            } else {
                value
            };
            if op == RuntimeOp::FloatToString && value.kind == ValueKind::F32 {
                op = RuntimeOp::SingleFloatToString;
            }
            regs.push(value.reg);
        }
        let result = self.alloc(self.value_kind(result_kind)?);
        self.instructions.push(Instr::RuntimeCall {
            dst: result.reg,
            op,
            args: regs,
            kind: result.kind,
            span,
        });
        Ok(result)
    }

    /// Lowers a call of the text operation `function`: its arguments in its
    /// parameters' kinds, an `<integer>` widened to one, and for an
    /// operation that can reject its argument, the check its rejection
    /// signals ([`TextCheck`]).
    pub(super) fn lower_text_call(
        &mut self,
        function: sem::TextFunction,
        args: &[sem::Expr],
        span: Span,
    ) -> Result<Value, LowerError> {
        let checked = function.checked_arg();
        let mut regs = Vec::with_capacity(args.len());
        let mut check = None;
        for (index, (arg, kind)) in args.iter().zip(function.params()).enumerate() {
            let mut value = self.lower_expr(arg)?;
            if *kind == interloko_runtime::TextKind::Integer
                && matches!(value.kind, ValueKind::I32 | ValueKind::U32)
            {
                value = self.widen_integer(value, arg.span());
            }
            if value_type_of_kind(value.kind) != Some(kind.value_type()) {
                return Err(invalid_semantic(
                    "a text operation's argument has the wrong kind",
                ));
            }
            if checked == Some(index) {
                // The class the argument should have named: a character, or
                // a position in the string.
                let expected = match function {
                    sem::TextFunction::CharacterFromInteger
                    | sem::TextFunction::CheckCharacter
                    | sem::TextFunction::DigitValue => sem::BuiltinValueClass::Character,
                    _ => sem::BuiltinValueClass::StringPosition,
                };
                let expected = builtin_class(self.module, expected)
                    .ok_or_else(|| invalid_semantic("a text class is missing"))?;
                check = Some(Box::new(TextCheck {
                    kind: value.kind,
                    type_error: type_error_site(
                        TypeErrorKind::Range,
                        class_expected(expected),
                        check_site_name(self.site_owner, None, span),
                        span,
                    ),
                }));
            }
            regs.push(value.reg);
        }
        if regs.len() != function.params().len() {
            return Err(invalid_semantic("a text operation has the wrong arity"));
        }
        let result = match function.result() {
            interloko_runtime::TextKind::Integer => ValueKind::I64,
            interloko_runtime::TextKind::Boolean => ValueKind::Bool,
            interloko_runtime::TextKind::Character => ValueKind::Char,
            interloko_runtime::TextKind::Position => ValueKind::Position,
            interloko_runtime::TextKind::String => {
                ValueKind::Object(builtin_class(self.module, sem::BuiltinValueClass::String))
            }
            interloko_runtime::TextKind::Builder => ValueKind::Object(builtin_class(
                self.module,
                sem::BuiltinValueClass::StringBuilder,
            )),
            interloko_runtime::TextKind::Symbol => {
                ValueKind::Object(builtin_class(self.module, sem::BuiltinValueClass::Symbol))
            }
        };
        let result = self.alloc(result);
        self.instructions.push(Instr::TextCall {
            dst: result.reg,
            function,
            args: regs,
            check,
            share: None,
            span,
        });
        Ok(result)
    }

    /// Lowers one step of a `for` over a `<string>`
    /// ([`sem::Intrinsic::StringStep`]): the character at the loop's
    /// position, which advances in its own register.
    pub(super) fn lower_string_step(
        &mut self,
        args: &[sem::Expr],
        span: Span,
    ) -> Result<Value, LowerError> {
        let [string, sem::Expr::Local { local, .. }] = args else {
            return Err(invalid_semantic(
                "a string step takes a string and its loop's position",
            ));
        };
        let string = self.lower_expr(string)?;
        let position = self
            .local_regs
            .get(local.0 as usize)
            .and_then(|value| *value)
            .ok_or_else(|| invalid_semantic("a string step's position has no register"))?;
        if position.kind != ValueKind::Position
            || self.current_local(*local).is_some_and(|local| local.shared)
            || self
                .unboxed_locals
                .iter()
                .any(|(unboxed, _)| *unboxed == position.reg)
        {
            return Err(invalid_semantic(
                "a string step's position is not a register of its own",
            ));
        }
        let dst = self.alloc(ValueKind::Char);
        self.instructions.push(Instr::StringStep {
            dst: dst.reg,
            position: position.reg,
            string: string.reg,
            span,
        });
        Ok(dst)
    }

    /// Lowers an intrinsic's arguments as its runtime operation takes them:
    /// boxed where it takes an `<object>`, and integers widened.
    pub(super) fn lower_runtime_args(
        &mut self,
        op: RuntimeOp,
        args: &[sem::Expr],
    ) -> Result<Vec<Value>, LowerError> {
        args.iter()
            .enumerate()
            .map(|(index, arg)| {
                let value = self.lower_expr(arg)?;
                Ok(if runtime_op_arg_is_any(op, index) {
                    self.box_any(value, arg.span())?
                } else if matches!(value.kind, ValueKind::I32 | ValueKind::U32) {
                    self.widen_integer(value, arg.span())
                } else {
                    value
                })
            })
            .collect()
    }

    /// Lowers `make(<vector>, ...)` or `make(<stretchy-vector>, ...)`: the
    /// class, then the size and fill sem checked.
    pub(super) fn lower_make_vector(
        &mut self,
        intrinsic: sem::Intrinsic,
        args: &[sem::Expr],
        result_kind: sem::ValueKind,
        span: Span,
    ) -> Result<Value, LowerError> {
        let builtin = if intrinsic == sem::Intrinsic::MakeVector {
            sem::BuiltinValueClass::Vector
        } else {
            sem::BuiltinValueClass::StretchyVector
        };
        let class = self
            .module
            .builtin_value_class(builtin)
            .ok_or_else(|| invalid_semantic("a vector class is missing"))?;
        let class_reg = self.alloc(ValueKind::U64);
        self.instructions.push(Instr::ConstU64 {
            dst: class_reg.reg,
            value: u64::from(class.0),
            span,
        });
        let [size, fill] = args else {
            return Err(invalid_semantic("make of a vector takes a size and a fill"));
        };
        let size = self.lower_expr(size)?;
        let size = if matches!(size.kind, ValueKind::I32 | ValueKind::U32) {
            self.widen_integer(size, span)
        } else {
            size
        };
        let fill = self.lower_expr(fill)?;
        let fill = self.box_any(fill, span)?;
        let result = self.alloc(self.value_kind(result_kind)?);
        self.instructions.push(Instr::RuntimeCall {
            dst: result.reg,
            op: RuntimeOp::MakeVector,
            args: vec![class_reg.reg, size.reg, fill.reg],
            kind: result.kind,
            span,
        });
        Ok(result)
    }

    /// Lowers `element(v, i)` or `element-setter(x, v, i)` of a vector. An
    /// index outside the vector signals a `type-error.range` whose expected
    /// type is the vector's indices, read when the check fails; a
    /// `use-value` replacement index is tried in its place:
    ///
    /// ```text
    /// retry:   dst = runtime.vector-element v i else failed
    ///          jmp done
    /// failed:  n = runtime.size v
    ///          [setter: when 0 <= i < n, the vector is constant: signal
    ///           <immutable-collection-error>, whose use-value is dst]
    ///          i = signal type-error(i, n) -> retry
    /// done:
    /// ```
    pub(super) fn lower_vector_access(
        &mut self,
        intrinsic: sem::Intrinsic,
        args: &[sem::Expr],
        span: Span,
    ) -> Result<Value, LowerError> {
        let (op, index_at, vector_at) = match intrinsic {
            sem::Intrinsic::VectorElement => (RuntimeOp::VectorElement, 1, 0),
            _ => (RuntimeOp::VectorElementSetter, 2, 1),
        };
        let mut values = self.lower_runtime_args(op, args)?;
        // A replacement index lands in a register of the access's own, not
        // in a local the index came from.
        let index = self.alloc(ValueKind::I64);
        self.instructions.push(Instr::Move {
            dst: index.reg,
            src: values[index_at].reg,
            span,
        });
        values[index_at] = index;
        let vector = values[vector_at];
        // The kernel method makes the check wherever it runs, inline or
        // called, so its site names the method rather than a place.
        let method = if op == RuntimeOp::VectorElement {
            "element(<vector>)"
        } else {
            "element-setter(<vector>)"
        };
        let type_error = Box::new(TypeErrorSite {
            indices: true,
            ..*type_error_site(
                TypeErrorKind::Range,
                range_expected(IntRange {
                    min: Some(0),
                    max: None,
                }),
                format!("kernel:{method}"),
                span,
            )
        });
        let result = self.alloc(ValueKind::Any);
        let [retry, failed, done] = core::array::from_fn(|_| self.alloc_label());
        self.instructions.extend([
            Instr::Jump { label: retry, span },
            Instr::Label { label: retry },
            Instr::CheckedRuntimeCall {
                dst: result.reg,
                op,
                args: values.iter().map(|value| value.reg).collect(),
                failed,
                span,
            },
            Instr::Jump { label: done, span },
            Instr::Label { label: failed },
        ]);
        let size = self.alloc(ValueKind::I64);
        self.instructions.push(Instr::RuntimeCall {
            dst: size.reg,
            op: RuntimeOp::CollectionSize,
            args: vec![vector.reg],
            kind: ValueKind::I64,
            span,
        });
        if op == RuntimeOp::VectorElementSetter {
            // A store at an index inside the vector failed because the
            // vector is constant.
            let [nonnegative, inside, outside] = core::array::from_fn(|_| self.alloc_label());
            let zero = self.alloc(ValueKind::I64);
            let [at_least_zero, below_size] = core::array::from_fn(|_| self.alloc(ValueKind::Bool));
            self.instructions.extend([
                Instr::ConstI64 {
                    dst: zero.reg,
                    value: 0,
                    span,
                },
                Instr::I64Compare {
                    dst: at_least_zero.reg,
                    op: sem::CompareOp::Ge,
                    lhs: index.reg,
                    rhs: zero.reg,
                    span,
                },
                Instr::Branch {
                    cond: at_least_zero.reg,
                    then_label: nonnegative,
                    else_label: outside,
                    span,
                },
                Instr::Label { label: nonnegative },
                Instr::I64Compare {
                    dst: below_size.reg,
                    op: sem::CompareOp::Lt,
                    lhs: index.reg,
                    rhs: size.reg,
                    span,
                },
                Instr::Branch {
                    cond: below_size.reg,
                    then_label: inside,
                    else_label: outside,
                    span,
                },
                Instr::Label { label: inside },
            ]);
            let collection = self.box_any(vector, span)?;
            let condition = self.collection_condition(
                sem::ConditionClass::ImmutableCollectionError,
                &[collection.reg],
                interloko_model::condition::IMMUTABLE_COLLECTION_CODE,
                span,
            )?;
            self.instructions.extend([
                Instr::Signal {
                    dsts: vec![result.reg],
                    condition,
                    span,
                },
                Instr::Jump { label: done, span },
                Instr::Label { label: outside },
            ]);
        }
        self.instructions.extend([
            Instr::SignalTypeError {
                dst: index.reg,
                values: vec![index.reg, size.reg],
                type_error,
                resume: retry,
                span,
            },
            Instr::Label { label: done },
        ]);
        Ok(result)
    }

    /// Lowers `element(t, k)` of a `<table>`. A key the table lacks signals
    /// a `<not-found-error>`, whose `use-value` replacement is the element.
    pub(super) fn lower_table_element(
        &mut self,
        args: &[sem::Expr],
        span: Span,
    ) -> Result<Value, LowerError> {
        let values = self.lower_runtime_args(RuntimeOp::TableElement, args)?;
        let [table, key] = values.as_slice() else {
            return Err(invalid_semantic("element of a table takes two arguments"));
        };
        let result = self.alloc(ValueKind::Any);
        let [failed, done] = core::array::from_fn(|_| self.alloc_label());
        self.instructions.extend([
            Instr::CheckedRuntimeCall {
                dst: result.reg,
                op: RuntimeOp::TableElement,
                args: vec![table.reg, key.reg],
                failed,
                span,
            },
            Instr::Jump { label: done, span },
            Instr::Label { label: failed },
        ]);
        let collection = self.box_any(*table, span)?;
        let condition = self.collection_condition(
            sem::ConditionClass::NotFoundError,
            &[collection.reg, key.reg],
            interloko_model::condition::NOT_FOUND_CODE,
            span,
        )?;
        self.instructions.extend([
            Instr::Signal {
                dsts: vec![result.reg],
                condition,
                span,
            },
            // A signal does not end its block; the jump does.
            Instr::Jump { label: done, span },
            Instr::Label { label: done },
        ]);
        Ok(result)
    }

    /// Lowers a `for` loop's step through a `<table>`: finding its next
    /// entry position, or reading the value at one. A table whose keys
    /// changed since the loop began signals a `<collection-modified-error>`,
    /// whose `use-value` replacement is the result.
    pub(super) fn lower_table_iteration(
        &mut self,
        intrinsic: sem::Intrinsic,
        args: &[sem::Expr],
        span: Span,
    ) -> Result<Value, LowerError> {
        let op = runtime_op_for_intrinsic(intrinsic)
            .ok_or_else(|| invalid_semantic("intrinsic has no runtime operation"))?;
        let values = self.lower_runtime_args(op, args)?;
        let kind = if op == RuntimeOp::TableNextPosition {
            ValueKind::I64
        } else {
            ValueKind::Any
        };
        let result = self.alloc(kind);
        let [failed, done] = core::array::from_fn(|_| self.alloc_label());
        self.instructions.extend([
            Instr::CheckedRuntimeCall {
                dst: result.reg,
                op,
                args: values.iter().map(|value| value.reg).collect(),
                failed,
                span,
            },
            Instr::Jump { label: done, span },
            Instr::Label { label: failed },
        ]);
        let table = values
            .first()
            .copied()
            .ok_or_else(|| invalid_semantic("a table iteration step takes the table"))?;
        let collection = self.box_any(table, span)?;
        let condition = self.collection_condition(
            sem::ConditionClass::CollectionModifiedError,
            &[collection.reg],
            interloko_model::condition::COLLECTION_MODIFIED_CODE,
            span,
        )?;
        self.instructions.extend([
            Instr::Signal {
                dsts: vec![result.reg],
                condition,
                span,
            },
            // A signal does not end its block; the jump does.
            Instr::Jump { label: done, span },
            Instr::Label { label: done },
        ]);
        Ok(result)
    }

    /// Makes the kernel collection condition `class` from its leading
    /// `<object>` slots' `values`, then its stable `code`.
    pub(super) fn collection_condition(
        &mut self,
        class: sem::ConditionClass,
        values: &[Reg],
        code: &str,
        span: Span,
    ) -> Result<Reg, LowerError> {
        let condition_class = self
            .module
            .condition_class(class)
            .ok_or_else(|| invalid_semantic("a collection condition class is missing"))?;
        let string_class = self
            .module
            .builtin_value_class(sem::BuiltinValueClass::String)
            .ok_or_else(|| invalid_semantic("the <string> class is missing"))?;
        let code_reg = self.alloc(ValueKind::Object(Some(string_class)));
        self.instructions.push(Instr::StringLiteral {
            dst: code_reg.reg,
            value: code.into(),
            class: string_class,
            span,
        });
        let condition = self.alloc(ValueKind::Object(Some(condition_class)));
        let mut fields = values.to_vec();
        fields.push(code_reg.reg);
        self.instructions.push(Instr::MakeObject {
            dst: condition.reg,
            class: condition_class,
            fields,
            span,
        });
        Ok(condition.reg)
    }

    pub(super) fn lower_signal(
        &mut self,
        condition: &sem::Expr,
        condition_class: sem::ClassId,
        result_kinds: &[sem::ValueKind],
        span: Span,
    ) -> Result<Value, LowerError> {
        let mut results =
            self.lower_signal_results(condition, condition_class, result_kinds, span)?;
        if results.len() != 1 {
            return Err(invalid_semantic(
                "multiple-value signal used in a scalar expression",
            ));
        }
        Ok(results.remove(0))
    }

    pub(super) fn lower_signal_results(
        &mut self,
        condition: &sem::Expr,
        condition_class: sem::ClassId,
        result_kinds: &[sem::ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let condition = self.lower_expr(condition)?;
        let ValueKind::Object(Some(lowered_class)) = condition.kind else {
            return Err(invalid_semantic("signal condition is not an object"));
        };
        if !self
            .module
            .is_same_or_subclass(lowered_class, condition_class)
        {
            return Err(invalid_semantic(
                "signal condition class does not match its semantic class",
            ));
        }
        let results = self
            .value_kinds(result_kinds)?
            .into_iter()
            .map(|kind| self.alloc(kind))
            .collect::<Vec<_>>();
        self.instructions.push(Instr::Signal {
            dsts: results.iter().map(|result| result.reg).collect(),
            condition: condition.reg,
            span,
        });
        results
            .into_iter()
            .map(|result| self.check_resumed_scalar(result, span))
            .collect()
    }

    /// Checks a result a signal resumed with when its register type does
    /// not establish its class: a `<character>` must be a scalar value and
    /// a `<string-position>` an offset some string can have, while a
    /// `use-value` restart can supply any `u32` or `i64`. A value that is
    /// not one signals a `type-error.entry` whose replacement is checked
    /// again. Any other value is returned as it is.
    pub(super) fn check_resumed_scalar(
        &mut self,
        value: Value,
        span: Span,
    ) -> Result<Value, LowerError> {
        let (function, class) = match value.kind {
            ValueKind::Char => (
                sem::TextFunction::CheckCharacter,
                sem::BuiltinValueClass::Character,
            ),
            ValueKind::Position => (
                sem::TextFunction::CheckPositionValue,
                sem::BuiltinValueClass::StringPosition,
            ),
            _ => return Ok(value),
        };
        let result = self.alloc(value.kind);
        let class = builtin_class(self.module, class)
            .ok_or_else(|| invalid_semantic("a text class is missing"))?;
        self.instructions.push(Instr::TextCall {
            dst: result.reg,
            function,
            args: vec![value.reg],
            check: Some(Box::new(TextCheck {
                kind: value.kind,
                type_error: type_error_site(
                    TypeErrorKind::Entry,
                    class_expected(class),
                    check_site_name(self.site_owner, None, span),
                    span,
                ),
            })),
            share: None,
            span,
        });
        Ok(result)
    }

    /// Lowers `handle` as a dynamic handler binding around a protected body.
    ///
    /// The body runs in a region whose clauses pop the binding on every
    /// abnormal exit. A restart addressed to this activation's token runs the
    /// recovery expression here; any other exception continues outward.
    pub(super) fn lower_handle_results(
        &mut self,
        body: &sem::Expr,
        restart: &sem::Restart,
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let result_kinds = self.value_kinds(&restart.result_kinds)?;
        let results = result_kinds
            .iter()
            .copied()
            .map(|kind| self.alloc(kind))
            .collect::<Vec<_>>();
        let guard = restart
            .guard
            .as_deref()
            .map(|guard| self.lower_expr(guard))
            .transpose()?
            .map(|guard| guard.reg);
        let token = self.alloc(ValueKind::U64);
        let descriptor = self
            .ids
            .restarts
            .iter()
            .position(|site| {
                site.span == (span.start..span.end) && site.class == restart.specializer
            })
            .ok_or_else(|| invalid_semantic("handle site has no restart descriptor"))?;
        self.instructions.push(Instr::PushHandler {
            dst: token.reg,
            descriptor,
            guard,
            span,
        });

        let restart_label = self.alloc_label();
        let unwind_label = self.alloc_label();
        let join_label = self.alloc_label();
        self.enter_region(
            vec![
                Catch::Tag {
                    tag: ControlTag::Restart,
                    target: restart_label,
                },
                Catch::All {
                    target: unwind_label,
                },
            ],
            span,
        );
        let body_values = self.lower_results_expr(body)?;
        self.instructions.push(Instr::LeaveRegion);
        if body_values.len() != results.len() {
            return Err(invalid_semantic("handle body arity does not match restart"));
        }
        let body_reachable = body_values.iter().all(|value| value.reachable);
        if body_reachable {
            self.instructions.push(Instr::PopBinding {
                token: token.reg,
                span,
            });
            self.move_results(&results, &body_values, body.span())?;
            self.instructions.push(Instr::Jump {
                label: join_label,
                span,
            });
        }

        let unwound = self.alloc(ValueKind::Exn);
        self.instructions.push(Instr::CatchTarget {
            label: unwind_label,
            params: vec![unwound.reg],
        });
        self.instructions.push(Instr::PopBinding {
            token: token.reg,
            span,
        });
        self.instructions.push(Instr::Rethrow {
            exception: unwound.reg,
            span,
        });

        let target = self.alloc(ValueKind::U64);
        let caught = self.alloc(ValueKind::Object(None));
        let restarted = self.alloc(ValueKind::Exn);
        self.instructions.push(Instr::CatchTarget {
            label: restart_label,
            params: vec![target.reg, caught.reg, restarted.reg],
        });
        self.instructions.push(Instr::PopBinding {
            token: token.reg,
            span,
        });
        let mine = self.alloc(ValueKind::Bool);
        let mine_label = self.alloc_label();
        let onward_label = self.alloc_label();
        self.instructions.push(Instr::EqU64 {
            dst: mine.reg,
            lhs: target.reg,
            rhs: token.reg,
            span,
        });
        self.instructions.push(Instr::Branch {
            cond: mine.reg,
            then_label: mine_label,
            else_label: onward_label,
            span,
        });
        self.instructions.push(Instr::Label {
            label: onward_label,
        });
        self.instructions.push(Instr::Rethrow {
            exception: restarted.reg,
            span,
        });

        self.instructions.push(Instr::Label { label: mine_label });
        if let Some(local_id) = restart.condition_local {
            let condition = self.alloc(ValueKind::Object(Some(restart.specializer)));
            self.instructions.push(Instr::Move {
                dst: condition.reg,
                src: caught.reg,
                span: restart.span,
            });
            self.set_local(local_id, condition)?;
            let local = self
                .current_local(local_id)
                .ok_or_else(|| invalid_semantic("restart condition local id is out of range"))?;
            self.locals.push(Local {
                source: local_id,
                name: local.name.clone(),
                kind: condition.kind,
                reg: condition.reg,
            });
        }
        let restart_values = self.lower_results_expr(&restart.body)?;
        if restart_values.len() != results.len() {
            return Err(invalid_semantic("restart arity does not match handle"));
        }
        let restart_reachable = restart_values.iter().all(|value| value.reachable);
        if restart_reachable {
            self.move_results(&results, &restart_values, restart.body.span())?;
            self.instructions.push(Instr::Jump {
                label: join_label,
                span,
            });
        }

        self.instructions.push(Instr::Label { label: join_label });
        Ok(results
            .into_iter()
            .map(|result| Value {
                reachable: body_reachable || restart_reachable,
                ..result
            })
            .collect())
    }
}

/// Describes one `handle` site as a restart: named after its class, with the
/// condition as its parameter when the recovery binds it.
pub(super) fn restart_descriptor(
    uses: &CallableUses<'_>,
    restart: &sem::Restart,
    span: Span,
) -> RestartDescriptor {
    let class_name = uses
        .classes
        .get(restart.specializer.0 as usize)
        .map_or("condition", |class| class.name.as_str());
    let parameters = restart
        .condition_local
        .and_then(|local| uses.locals.get(local.0 as usize))
        .map(|local| RestartParameter {
            name: local.name.clone(),
            class: restart.specializer,
        })
        .into_iter()
        .collect();
    RestartDescriptor {
        name: class_name
            .trim_start_matches('<')
            .trim_end_matches('>')
            .into(),
        class: restart.specializer,
        parameters,
        span: span.start..span.end,
    }
}

/// The runtime operation that serves `intrinsic`, or `None` for the text
/// and character intrinsics, which lower on their own
/// ([`BodyLowering::lower_text_call`]).
pub(super) fn runtime_op_for_intrinsic(intrinsic: sem::Intrinsic) -> Option<RuntimeOp> {
    Some(match intrinsic {
        sem::Intrinsic::Text(_)
        | sem::Intrinsic::StringStep
        | sem::Intrinsic::CharCompare(_)
        | sem::Intrinsic::CharToInteger
        | sem::Intrinsic::PositionCompare(_)
        | sem::Intrinsic::PositionToInteger
        | sem::Intrinsic::IntegerDivision(_) => return None,
        sem::Intrinsic::ObjectClass => RuntimeOp::ObjectClass,
        sem::Intrinsic::ClassName => RuntimeOp::ClassName,
        sem::Intrinsic::ClassDirectSuperclass => RuntimeOp::ClassDirectSuperclass,
        sem::Intrinsic::ClassDirectSlots => RuntimeOp::ClassDirectSlots,
        sem::Intrinsic::ClassEffectiveSlots => RuntimeOp::ClassEffectiveSlots,
        sem::Intrinsic::SlotName => RuntimeOp::SlotName,
        sem::Intrinsic::SlotType => RuntimeOp::SlotType,
        sem::Intrinsic::SlotInitKeyword => RuntimeOp::SlotInitKeyword,
        sem::Intrinsic::SlotMutable => RuntimeOp::SlotMutable,
        sem::Intrinsic::SlotGetter => RuntimeOp::SlotGetter,
        sem::Intrinsic::SlotSetter => RuntimeOp::SlotSetter,
        sem::Intrinsic::GenericFunctionName => RuntimeOp::GenericFunctionName,
        sem::Intrinsic::GenericFunctionMethods => RuntimeOp::GenericFunctionMethods,
        sem::Intrinsic::MethodGenericFunction => RuntimeOp::MethodGenericFunction,
        sem::Intrinsic::MethodSpecializers => RuntimeOp::MethodSpecializers,
        sem::Intrinsic::CollectionSize => RuntimeOp::CollectionSize,
        sem::Intrinsic::VectorElement => RuntimeOp::VectorElement,
        sem::Intrinsic::VectorElementOr => RuntimeOp::VectorElementOr,
        sem::Intrinsic::VectorElementSetter => RuntimeOp::VectorElementSetter,
        sem::Intrinsic::StretchyAdd => RuntimeOp::StretchyAdd,
        sem::Intrinsic::TableElement => RuntimeOp::TableElement,
        sem::Intrinsic::TableElementOr => RuntimeOp::TableElementOr,
        sem::Intrinsic::TableElementSetter => RuntimeOp::TableElementSetter,
        sem::Intrinsic::TableKeyExists => RuntimeOp::TableKeyExists,
        sem::Intrinsic::TableRemoveKey => RuntimeOp::TableRemoveKey,
        sem::Intrinsic::MakeVector | sem::Intrinsic::MakeStretchyVector => RuntimeOp::MakeVector,
        sem::Intrinsic::MakeTable => RuntimeOp::MakeTable,
        sem::Intrinsic::TableVersion => RuntimeOp::TableVersion,
        sem::Intrinsic::TablePositions => RuntimeOp::TablePositions,
        sem::Intrinsic::TableNextPosition => RuntimeOp::TableNextPosition,
        sem::Intrinsic::TablePositionValue => RuntimeOp::TablePositionValue,
        sem::Intrinsic::TablePositionKey => RuntimeOp::TablePositionKey,
        sem::Intrinsic::VectorConstant => RuntimeOp::VectorConstant,
        sem::Intrinsic::ListPair => RuntimeOp::ListPair,
        sem::Intrinsic::ListHead => RuntimeOp::ListHead,
        sem::Intrinsic::ListTail => RuntimeOp::ListTail,
        sem::Intrinsic::ListHeadSetter => RuntimeOp::ListHeadSetter,
        sem::Intrinsic::ListTailSetter => RuntimeOp::ListTailSetter,
        sem::Intrinsic::EmptyList => RuntimeOp::EmptyList,
        sem::Intrinsic::Unsupplied => RuntimeOp::Unsupplied,
        sem::Intrinsic::KeywordAbsent => RuntimeOp::KeywordAbsent,
        sem::Intrinsic::FloatToString => RuntimeOp::FloatToString,
        sem::Intrinsic::IntegerToString => RuntimeOp::IntegerToString,
        sem::Intrinsic::Concatenate => RuntimeOp::Concatenate,
        sem::Intrinsic::InstanceOfType => RuntimeOp::InstanceOfType,
        sem::Intrinsic::LimitedIntegerBase => RuntimeOp::LimitedIntegerBase,
        sem::Intrinsic::LimitedIntegerMin => RuntimeOp::LimitedIntegerMin,
        sem::Intrinsic::LimitedIntegerMax => RuntimeOp::LimitedIntegerMax,
        sem::Intrinsic::SubclassTypeClass => RuntimeOp::SubclassTypeClass,
        sem::Intrinsic::TypeName => RuntimeOp::TypeName,
    })
}

pub(super) fn runtime_op_arg_is_any(op: RuntimeOp, index: usize) -> bool {
    match op {
        RuntimeOp::ObjectClass
        | RuntimeOp::ClassName
        | RuntimeOp::ClassDirectSuperclass
        | RuntimeOp::ClassDirectSlots
        | RuntimeOp::ClassEffectiveSlots
        | RuntimeOp::SlotName
        | RuntimeOp::SlotType
        | RuntimeOp::SlotInitKeyword
        | RuntimeOp::SlotMutable
        | RuntimeOp::SlotGetter
        | RuntimeOp::SlotSetter
        | RuntimeOp::GenericFunctionName
        | RuntimeOp::GenericFunctionMethods
        | RuntimeOp::MethodGenericFunction
        | RuntimeOp::MethodSpecializers
        | RuntimeOp::LimitedIntegerBase
        | RuntimeOp::LimitedIntegerMin
        | RuntimeOp::LimitedIntegerMax
        | RuntimeOp::SubclassTypeClass
        | RuntimeOp::TypeName => index == 0,
        // Collections travel as the objects they are; elements, keys,
        // values and defaults as boxed `<object>`s.
        RuntimeOp::CollectionSize
        | RuntimeOp::VectorElement
        | RuntimeOp::MakeTable
        | RuntimeOp::VectorTail
        | RuntimeOp::TableVersion
        | RuntimeOp::TablePositions
        | RuntimeOp::TableNextPosition
        | RuntimeOp::TablePositionValue
        | RuntimeOp::TablePositionKey
        | RuntimeOp::VectorConstant => false,
        RuntimeOp::VectorElementOr | RuntimeOp::MakeVector => index == 2,
        RuntimeOp::VectorElementSetter => index == 0,
        RuntimeOp::StretchyAdd
        | RuntimeOp::TableElement
        | RuntimeOp::TableKeyExists
        | RuntimeOp::TableRemoveKey => index == 1,
        RuntimeOp::TableElementOr => index != 0,
        RuntimeOp::TableElementSetter => index != 1,
        RuntimeOp::Unsupplied | RuntimeOp::InternSymbol => false,
        // A pair's parts and a stored value are boxed `<object>`s; a list
        // travels as the object it is.
        RuntimeOp::ListPair => true,
        RuntimeOp::ListHead | RuntimeOp::ListTail | RuntimeOp::EmptyList => false,
        RuntimeOp::ListHeadSetter | RuntimeOp::ListTailSetter => index == 0,
        RuntimeOp::IsKeywordAbsent => true,
        RuntimeOp::KeywordAbsent => false,
        RuntimeOp::InstanceOfType => true,
        RuntimeOp::LimitedIntegerType => false,
        RuntimeOp::ClassMetaObject
        | RuntimeOp::ClassMetaId
        | RuntimeOp::GenericMetaObject
        | RuntimeOp::MethodMetaObject
        | RuntimeOp::SlotDescriptorObject
        | RuntimeOp::FloatToString
        | RuntimeOp::SingleFloatToString
        | RuntimeOp::IntegerToString
        | RuntimeOp::Concatenate => false,
    }
}
