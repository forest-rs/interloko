//! Textual formatting for lowered Interloko IR modules and instructions.

use alloc::format;
use alloc::string::String;
use core::fmt;

use execution_tape::program::Reg;

use crate::sem;
use crate::syntax::Span;
use interloko_runtime::control::TypeErrorSite;

use super::*;

/// Stable dump name for a control tag.
#[must_use]
pub fn control_tag_name(tag: ControlTag) -> String {
    match tag {
        ControlTag::Restart => "restart".into(),
        ControlTag::Exit(signature) => format!("exit#{}", signature.0),
        ControlTag::Retry => "retry".into(),
        ControlTag::StackOverflow => "stack-overflow".into(),
    }
}

fn runtime_op_name(op: RuntimeOp) -> &'static str {
    match op {
        RuntimeOp::ClassMetaObject => "class-object",
        RuntimeOp::ClassMetaId => "class-id",
        RuntimeOp::GenericMetaObject => "generic-object",
        RuntimeOp::MethodMetaObject => "method-object",
        RuntimeOp::SlotDescriptorObject => "slot-descriptor-object",
        RuntimeOp::ObjectClass => "object-class",
        RuntimeOp::ClassName => "class-name",
        RuntimeOp::ClassDirectSuperclass => "class-direct-superclass",
        RuntimeOp::ClassDirectSlots => "class-direct-slots",
        RuntimeOp::ClassEffectiveSlots => "class-effective-slots",
        RuntimeOp::SlotName => "slot-name",
        RuntimeOp::SlotType => "slot-type",
        RuntimeOp::SlotInitKeyword => "slot-init-keyword",
        RuntimeOp::SlotMutable => "slot-mutable?",
        RuntimeOp::SlotGetter => "slot-getter",
        RuntimeOp::SlotSetter => "slot-setter",
        RuntimeOp::GenericFunctionName => "generic-function-name",
        RuntimeOp::GenericFunctionMethods => "generic-function-methods",
        RuntimeOp::MethodGenericFunction => "method-generic-function",
        RuntimeOp::MethodSpecializers => "method-specializers",
        RuntimeOp::MakeVector => "make-vector",
        RuntimeOp::MakeTable => "make-table",
        RuntimeOp::VectorTail => "vector-tail",
        RuntimeOp::CollectionSize => "size",
        RuntimeOp::VectorElement => "vector-element",
        RuntimeOp::VectorElementOr => "vector-element-or",
        RuntimeOp::VectorElementSetter => "vector-element-setter",
        RuntimeOp::StretchyAdd => "add!",
        RuntimeOp::TableElement => "table-element",
        RuntimeOp::TableElementOr => "table-element-or",
        RuntimeOp::TableElementSetter => "table-element-setter",
        RuntimeOp::TableKeyExists => "key-exists?",
        RuntimeOp::TableRemoveKey => "remove-key!",
        RuntimeOp::TableVersion => "table-version",
        RuntimeOp::TablePositions => "table-positions",
        RuntimeOp::TableNextPosition => "table-next-position",
        RuntimeOp::TablePositionValue => "table-position-value",
        RuntimeOp::TablePositionKey => "table-position-key",
        RuntimeOp::VectorConstant => "vector-constant?",
        RuntimeOp::ListPair => "pair",
        RuntimeOp::ListHead => "head",
        RuntimeOp::ListTail => "tail",
        RuntimeOp::ListHeadSetter => "head-setter",
        RuntimeOp::ListTailSetter => "tail-setter",
        RuntimeOp::EmptyList => "empty-list",
        RuntimeOp::Unsupplied => "unsupplied",
        RuntimeOp::IsKeywordAbsent => "keyword-absent?",
        RuntimeOp::KeywordAbsent => "keyword-absent",
        RuntimeOp::InternSymbol => "intern-symbol",
        RuntimeOp::FloatToString | RuntimeOp::SingleFloatToString => "float-to-string",
        RuntimeOp::IntegerToString => "integer-to-string",
        RuntimeOp::Concatenate => "concatenate",
        RuntimeOp::InstanceOfType => "instance?",
        RuntimeOp::LimitedIntegerType => "limited",
        RuntimeOp::LimitedIntegerBase => "limited-integer-base",
        RuntimeOp::LimitedIntegerMin => "limited-integer-min",
        RuntimeOp::LimitedIntegerMax => "limited-integer-max",
        RuntimeOp::SubclassTypeClass => "subclass-type-class",
        RuntimeOp::TypeName => "type-name",
    }
}

impl fmt::Display for LabelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bb{}", self.0)
    }
}

impl fmt::Display for Module {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "lowered module")?;
        for (index, function) in self.functions.iter().enumerate() {
            if index != 0 {
                writeln!(f)?;
            }
            self.fmt_function(f, function)?;
        }
        Ok(())
    }
}

impl Module {
    pub(super) fn fmt_function(
        &self,
        f: &mut fmt::Formatter<'_>,
        function: &Function,
    ) -> fmt::Result {
        write!(f, "fn l{} {}(", function.id.0, function.name)?;
        for (index, param) in function.params.iter().enumerate() {
            if index != 0 {
                write!(f, ", ")?;
            }
            write!(f, "%{} {}: ", param.reg, param.name)?;
            self.fmt_kind(f, param.kind)?;
        }
        write!(f, ") -> ")?;
        self.fmt_kind_list(f, &function.rets)?;
        self.fmt_kind_comment(f, function.kind)?;
        writeln!(f)?;

        for local in &function.locals {
            write!(
                f,
                "  local l{} {} = %{}: ",
                local.source.0, local.name, local.reg
            )?;
            self.fmt_kind(f, local.kind)?;
            writeln!(f)?;
        }
        for instr in &function.instructions {
            self.fmt_instr(f, instr)?;
        }
        Ok(())
    }

    fn fmt_kind_comment(&self, f: &mut fmt::Formatter<'_>, kind: FunctionKind) -> fmt::Result {
        match kind {
            FunctionKind::Function(id) => writeln!(f, " ; source function {}", id.0),
            FunctionKind::Method(id) => writeln!(f, " ; method {}", id.0),
            FunctionKind::Dispatcher(id) => writeln!(f, " ; dispatcher for generic {}", id.0),
            FunctionKind::CallableThunk { callable } => {
                writeln!(f, " ; callable thunk {callable:?}")
            }
            FunctionKind::Closure(id) => writeln!(f, " ; closure {}", id.0),
            FunctionKind::ExitThunk { signature } => {
                writeln!(f, " ; exit thunk for signature {}", signature.0)
            }
            FunctionKind::BoxedEntry { typed } => writeln!(f, " ; boxed entry of l{}", typed.0),
            FunctionKind::CallableParts => writeln!(f, " ; opens callable values"),
            FunctionKind::ConstantInitializer(id) => {
                writeln!(f, " ; initializer of constant {}", id.0)
            }
            FunctionKind::SlotDefault { class, slot } => {
                writeln!(f, " ; default of slot c{}.s{}", class.0, slot.0)
            }
            FunctionKind::Adapter { signature } => {
                writeln!(f, " ; adapter to signature {}", signature.0)
            }
        }
    }

    fn fmt_instr(&self, f: &mut fmt::Formatter<'_>, instr: &Instr) -> fmt::Result {
        match instr {
            Instr::Label { label } => writeln!(f, "{label}:"),
            Instr::ConstI64 { dst, value, span } => {
                write!(f, "  %{dst} = const.i64 {value}")?;
                fmt_span(f, *span)
            }
            Instr::ConstF64 { dst, value, span } => {
                write!(f, "  %{dst} = const.f64 {value}")?;
                fmt_span(f, *span)
            }
            Instr::Const32 { dst, value, span } => {
                let mnemonic = match value {
                    sem::Number32::I32(_) => "const.i32",
                    sem::Number32::U32(_) => "const.u32",
                    sem::Number32::F32(_) => "const.f32",
                };
                write!(f, "  %{dst} = {mnemonic} {value}")?;
                fmt_span(f, *span)
            }
            Instr::Num32Unary { dst, op, src, span } => {
                write!(f, "  %{dst} = {} %{src}", op.mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::Num32Binary {
                dst,
                op,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = {} %{lhs}, %{rhs}", op.mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::Num32Checked {
                dst,
                overflow,
                op,
                lhs,
                rhs,
                span,
            } => {
                write!(
                    f,
                    "  %{dst}, %{overflow} = {} %{lhs}, %{rhs}",
                    op.mnemonic()
                )?;
                fmt_span(f, *span)
            }
            Instr::ConvertChecked {
                dst,
                inexact,
                op,
                src,
                span,
            } => {
                write!(f, "  %{dst}, %{inexact} = {} %{src}", op.mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::ConstBool { dst, value, span } => {
                write!(f, "  %{dst} = const.bool {value}")?;
                fmt_span(f, *span)
            }
            Instr::StringLiteral {
                dst,
                value,
                class,
                span,
            } => {
                write!(f, "  %{dst} = literal.string ")?;
                fmt_quoted(f, value)?;
                write!(f, ": ")?;
                self.fmt_class(f, *class)?;
                fmt_span(f, *span)
            }
            Instr::SymbolLiteral {
                dst,
                name,
                class,
                span,
            } => {
                write!(f, "  %{dst} = literal.symbol #{name}: ")?;
                self.fmt_class(f, *class)?;
                fmt_span(f, *span)
            }
            Instr::ConstU64 { dst, value, span } => {
                write!(f, "  %{dst} = const.u64 {value}")?;
                fmt_span(f, *span)
            }
            Instr::ConstClass { dst, class, span } => {
                write!(f, "  %{dst} = const.class ")?;
                self.fmt_class(f, *class)?;
                fmt_span(f, *span)
            }
            Instr::ConstFunction {
                dst,
                function,
                span,
            } => {
                write!(f, "  %{dst} = const.function l{}", function.0)?;
                fmt_span(f, *span)
            }
            Instr::ClosureNew {
                dst,
                function,
                captures,
                span,
            } => {
                write!(f, "  %{dst} = closure.new l{}", function.0)?;
                self.fmt_arg_list(f, captures)?;
                fmt_span(f, *span)
            }
            Instr::CallableNew {
                dst,
                typed,
                boxed,
                shape,
                captures,
                span,
            } => {
                write!(f, "  %{dst} = callable.new l{}", typed.0)?;
                match boxed {
                    BoxedEntry::Function(function) => write!(f, " boxed l{}", function.0)?,
                    BoxedEntry::Shared {
                        entry,
                        shape: counts,
                    } => write!(f, " boxed %{entry} counts %{counts}")?,
                }
                write!(f, " shape {shape:#018x}")?;
                self.fmt_arg_list(f, captures)?;
                fmt_span(f, *span)
            }
            Instr::OpenCallable {
                typed,
                boxed,
                shape,
                callable,
                span,
            } => {
                let part = |reg: &Option<Reg>| {
                    reg.map_or_else(|| String::from("_"), |reg| format!("%{reg}"))
                };
                write!(
                    f,
                    "  {}, {}, {} = callable.open %{callable}",
                    part(typed),
                    part(boxed),
                    part(shape)
                )?;
                fmt_span(f, *span)
            }
            Instr::CaptureGet {
                dst,
                env,
                index,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = capture.get %{env}[{index}]: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::CellNew {
                dst,
                value,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = cell.new %{value}: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::CellGet {
                dst,
                cell,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = cell.get %{cell}: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::CellSet {
                cell,
                value,
                kind,
                span,
            } => {
                write!(f, "  cell.set %{cell}, %{value}: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::BoxValue {
                dst,
                src,
                from,
                span,
            } => {
                write!(f, "  %{dst} = box.any %{src}: ")?;
                self.fmt_kind(f, *from)?;
                fmt_span(f, *span)
            }
            Instr::I64Binary {
                dst,
                overflow,
                op,
                lhs,
                rhs,
                span,
            } => {
                write!(
                    f,
                    "  %{dst}, %{overflow} = {} %{lhs}, %{rhs}",
                    op.mnemonic()
                )?;
                fmt_span(f, *span)
            }
            Instr::I64Unchecked {
                dst,
                op,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = {} %{lhs}, %{rhs}", op.unchecked_mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::F64Binary {
                dst,
                op,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = {} %{lhs}, %{rhs}", op.mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::I64Bitwise {
                dst,
                op,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = {} %{lhs}, %{rhs}", op.mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::F64Unary { dst, op, src, span } => {
                write!(f, "  %{dst} = {} %{src}", op.mnemonic())?;
                fmt_span(f, *span)
            }
            Instr::I64ToF64 { dst, src, span } => {
                write!(f, "  %{dst} = i64.to_f64 %{src}")?;
                fmt_span(f, *span)
            }
            Instr::FloatCall {
                dst,
                function,
                args,
                span,
            } => {
                write!(f, "  %{dst} = float.call {}", function.symbol())?;
                self.fmt_arg_list(f, args)?;
                fmt_span(f, *span)
            }
            Instr::IntegerCall {
                dst,
                function,
                args,
                span,
            } => {
                write!(f, "  %{dst} = integer.call {}", function.symbol())?;
                self.fmt_arg_list(f, args)?;
                fmt_span(f, *span)
            }
            Instr::IntegerPower {
                dst,
                overflow,
                base,
                exponent,
                span,
            } => {
                write!(
                    f,
                    "  %{dst}, %{overflow} = integer.power %{base}, %{exponent}"
                )?;
                fmt_span(f, *span)
            }
            Instr::StringStep {
                dst,
                position,
                string,
                span,
            } => {
                write!(f, "  %{dst} = string.step %{string}, %{position}")?;
                fmt_span(f, *span)
            }
            Instr::TextCall {
                dst,
                function,
                args,
                check,
                share,
                span,
            } => {
                let checked = if check.is_some() { ".checked" } else { "" };
                write!(f, "  %{dst} = text.call{checked} {}", function.symbol())?;
                self.fmt_arg_list(f, args)?;
                match share {
                    Some(DecodeShare::Keeps(slot)) => write!(f, " keeps decode#{slot}")?,
                    Some(DecodeShare::Uses(slot)) => write!(f, " uses decode#{slot}")?,
                    None => {}
                }
                fmt_span(f, *span)
            }
            Instr::F64NotEqual {
                dst,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = f64.ne %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::F64ToI64 { dst, src, span } => {
                write!(f, "  %{dst} = f64.to_i64 %{src}")?;
                fmt_span(f, *span)
            }
            Instr::F64Compare {
                dst,
                op,
                lhs,
                rhs,
                span,
            } => {
                let op = match op {
                    sem::CompareOp::Eq => "f64.eq",
                    sem::CompareOp::Lt => "f64.lt",
                    sem::CompareOp::Le => "f64.le",
                    sem::CompareOp::Gt => "f64.gt",
                    sem::CompareOp::Ge => "f64.ge",
                };
                write!(f, "  %{dst} = {op} %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::I64Compare {
                dst,
                op,
                lhs,
                rhs,
                span,
            } => {
                let op = match op {
                    sem::CompareOp::Eq => "i64.eq",
                    sem::CompareOp::Lt => "i64.lt",
                    sem::CompareOp::Le => "i64.le",
                    sem::CompareOp::Gt => "i64.gt",
                    sem::CompareOp::Ge => "i64.ge",
                };
                write!(f, "  %{dst} = {op} %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::ValueEqual {
                dst,
                lhs,
                rhs,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = value.eq %{lhs}, %{rhs}: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::Identical {
                dst,
                lhs,
                rhs,
                by_handle,
                span,
            } => {
                let op = if *by_handle {
                    "identical.handle"
                } else {
                    "identical"
                };
                write!(f, "  %{dst} = {op} %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::ConstantRead {
                ready,
                value,
                key,
                span,
            } => {
                match value {
                    Some(value) => write!(f, "  %{ready}, %{value} = constant.read {key:#018x}")?,
                    None => write!(f, "  %{ready} = constant.read {key:#018x}")?,
                }
                fmt_span(f, *span)
            }
            Instr::ConstantClaim { dst, key, span } => {
                write!(f, "  %{dst} = constant.claim {key:#018x}")?;
                fmt_span(f, *span)
            }
            Instr::ConstantGet { dst, key, span } => {
                write!(f, "  %{dst} = constant.get {key:#018x}")?;
                fmt_span(f, *span)
            }
            Instr::ConstantSet { key, value, span } => {
                write!(f, "  constant.set {key:#018x}, %{value}")?;
                fmt_span(f, *span)
            }
            Instr::ConstantAbandon { key, span } => {
                write!(f, "  constant.abandon {key:#018x}")?;
                fmt_span(f, *span)
            }
            Instr::Call {
                dsts,
                callee,
                args,
                span,
            } => {
                write!(f, "  ")?;
                self.fmt_result_list(f, dsts)?;
                write!(f, " = call l{}", callee.0)?;
                self.fmt_arg_list(f, args)?;
                fmt_span(f, *span)
            }
            Instr::SelectMethod {
                dst,
                generic,
                args,
                span,
            } => {
                write!(f, "  %{dst} = select-method g{}", generic.0)?;
                self.fmt_arg_list(f, args)?;
                fmt_span(f, *span)
            }
            Instr::LinkedSend {
                dsts,
                method,
                callee,
                args,
                span,
            } => {
                write!(f, "  ")?;
                self.fmt_result_list(f, dsts)?;
                write!(f, " = linked-send m{} l{}", method.0, callee.0)?;
                self.fmt_arg_list(f, args)?;
                fmt_span(f, *span)
            }
            Instr::GuardedSend {
                dsts,
                generic,
                keys,
                args,
                guess,
                span,
            } => {
                write!(f, "  ")?;
                self.fmt_result_list(f, dsts)?;
                write!(f, " = guarded-send g{} keys", generic.0)?;
                self.fmt_arg_list(f, keys)?;
                if let Some((classes, method)) = guess {
                    write!(f, " guess {classes:?} m{}", method.0)?;
                }
                self.fmt_arg_list(f, args)?;
                fmt_span(f, *span)
            }
            Instr::CallIndirect {
                dsts,
                callee,
                args,
                rets,
                span,
                ..
            } => {
                write!(f, "  ")?;
                self.fmt_result_list(f, dsts)?;
                write!(f, " = call.indirect %{callee}")?;
                self.fmt_arg_list(f, args)?;
                write!(f, ": ")?;
                self.fmt_kind_list(f, rets)?;
                fmt_span(f, *span)
            }
            Instr::MakeObject {
                dst,
                class,
                fields,
                span,
            } => {
                write!(f, "  %{dst} = make ")?;
                self.fmt_class(f, *class)?;
                self.fmt_arg_list(f, fields)?;
                fmt_span(f, *span)
            }
            Instr::VectorLiteral {
                dst,
                elements,
                class,
                span,
            } => {
                write!(f, "  %{dst} = literal.vector ")?;
                self.fmt_class(f, *class)?;
                self.fmt_arg_list(f, elements)?;
                fmt_span(f, *span)
            }
            Instr::RuntimeCall {
                dst,
                op,
                args,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = runtime.{}", runtime_op_name(*op))?;
                self.fmt_arg_list(f, args)?;
                write!(f, ": ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::HostCall {
                dst,
                function,
                args,
                kind,
                span,
            } => {
                let name = self
                    .host_functions
                    .get(function.0 as usize)
                    .map_or("?", |function| function.name.as_str());
                write!(f, "  %{dst} = host.call h{} {name}", function.0)?;
                self.fmt_arg_list(f, args)?;
                write!(f, ": ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::ReadSlot {
                dst,
                receiver,
                class,
                slot,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = slot.read %{receiver}, ")?;
                self.fmt_slot(f, *class, *slot)?;
                write!(f, ": ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::WriteSlot {
                dst,
                receiver,
                value,
                class,
                slot,
                kind,
                span,
            } => {
                write!(f, "  %{dst} = slot.write %{receiver}, ")?;
                self.fmt_slot(f, *class, *slot)?;
                write!(f, ", %{value}: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_span(f, *span)
            }
            Instr::ClassOf {
                dst, object, span, ..
            } => {
                write!(f, "  %{dst} = class_of %{object}")?;
                fmt_span(f, *span)
            }
            Instr::UnboxValue {
                dst,
                value,
                class,
                kind,
                type_error,
                span,
            } => {
                write!(f, "  %{dst} = unbox ")?;
                self.fmt_class(f, *class)?;
                write!(f, ", %{value}: ")?;
                self.fmt_kind(f, *kind)?;
                fmt_type_error(f, &self.runtime, type_error)?;
                fmt_span(f, *span)
            }
            Instr::InstanceOf {
                dst,
                value,
                input,
                class,
                span,
            } => {
                write!(f, "  %{dst} = instance? %{value}: ")?;
                self.fmt_kind(f, *input)?;
                write!(f, ", ")?;
                self.fmt_class(f, *class)?;
                fmt_span(f, *span)
            }
            Instr::CastObject {
                dst,
                value,
                input,
                class,
                type_error,
                span,
            } => {
                write!(f, "  %{dst} = as ")?;
                self.fmt_class(f, *class)?;
                write!(f, ", %{value}: ")?;
                self.fmt_kind(f, *input)?;
                fmt_type_error(f, &self.runtime, type_error)?;
                fmt_span(f, *span)
            }
            Instr::CastClassObject {
                dst,
                value,
                input,
                bound,
                type_error,
                span,
            } => {
                write!(f, "  %{dst} = as class ")?;
                self.fmt_class(f, *bound)?;
                write!(f, ", %{value}: ")?;
                self.fmt_kind(f, *input)?;
                fmt_type_error(f, &self.runtime, type_error)?;
                fmt_span(f, *span)
            }
            Instr::EqU64 {
                dst,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = u64.eq %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::AddU64 {
                dst,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = u64.add %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::AndU64 {
                dst,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = u64.and %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::U64Field {
                dst,
                src,
                shift,
                mask,
                span,
            } => {
                write!(f, "  %{dst} = u64.field %{src} >> {shift} & {mask:#x}")?;
                fmt_span(f, *span)
            }
            Instr::ConstStr { dst, value, span } => {
                write!(f, "  %{dst} = const.str {value:?}")?;
                fmt_span(f, *span)
            }
            Instr::StrEq {
                dst,
                lhs,
                rhs,
                span,
            } => {
                write!(f, "  %{dst} = str.eq %{lhs}, %{rhs}")?;
                fmt_span(f, *span)
            }
            Instr::ArrayNew {
                dst,
                kind,
                values,
                span,
            } => {
                let element = match kind {
                    ArrayKind::Str => "str",
                    ArrayKind::Any => "any",
                };
                write!(f, "  %{dst} = array.new {element}[")?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "%{value}")?;
                }
                write!(f, "]")?;
                fmt_span(f, *span)
            }
            Instr::ArrayLen { dst, array, span } => {
                write!(f, "  %{dst} = array.len %{array}")?;
                fmt_span(f, *span)
            }
            Instr::ArrayGet {
                dst,
                array,
                index,
                span,
            } => {
                write!(f, "  %{dst} = array.get %{array}[%{index}]")?;
                fmt_span(f, *span)
            }
            Instr::Branch {
                cond,
                then_label,
                else_label,
                span,
            } => {
                write!(f, "  br %{cond}, {then_label}, {else_label}")?;
                fmt_span(f, *span)
            }
            Instr::Jump { label, span } => {
                write!(f, "  jmp {label}")?;
                fmt_span(f, *span)
            }
            Instr::Move { dst, src, span } => {
                write!(f, "  %{dst} = mov %{src}")?;
                fmt_span(f, *span)
            }
            Instr::Return { values, span } => {
                write!(f, "  return ")?;
                self.fmt_result_list(f, values)?;
                fmt_span(f, *span)
            }
            Instr::Trap { trap, span } => {
                write!(f, "  trap {} ({})", trap.code(), trap.description())?;
                fmt_span(f, *span)
            }
            Instr::SignalTypeError {
                dst,
                values,
                type_error,
                resume,
                span,
            } => {
                write!(
                    f,
                    "  {dst} = signal {} {} at {} (",
                    type_error.kind.code(),
                    type_error.expected.display(&self.runtime),
                    type_error.site
                )?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{value}")?;
                }
                write!(f, ") -> {resume}")?;
                fmt_span(f, *span)
            }
            Instr::PushHandler {
                dst,
                descriptor,
                guard,
                span,
            } => {
                write!(f, "  %{dst} = condition.push-handler restart#{descriptor}")?;
                if let Some(site) = self.restarts.get(*descriptor) {
                    write!(f, " ")?;
                    self.fmt_class(f, site.class)?;
                }
                if let Some(guard) = guard {
                    write!(f, " when %{guard}")?;
                }
                fmt_span(f, *span)
            }
            Instr::PopBinding { token, span } => {
                write!(f, "  control.pop %{token}")?;
                fmt_span(f, *span)
            }
            Instr::UnboxObject {
                dst,
                value,
                otherwise,
                span,
            } => {
                write!(f, "  %{dst} = unbox object %{value} else {otherwise}")?;
                fmt_span(f, *span)
            }
            Instr::CheckedRuntimeCall {
                dst,
                op,
                args,
                failed,
                span,
            } => {
                write!(f, "  %{dst} = runtime.{}", runtime_op_name(*op))?;
                for arg in args {
                    write!(f, " %{arg}")?;
                }
                write!(f, " else {failed}")?;
                fmt_span(f, *span)
            }
            Instr::NoApplicableMethod {
                dst,
                generic,
                arguments,
                span,
            } => {
                write!(
                    f,
                    "  %{dst} = condition.no-applicable-method g{} %{arguments}",
                    generic.0
                )?;
                fmt_span(f, *span)
            }
            Instr::Signal {
                dsts,
                condition,
                span,
            } => {
                write!(f, "  ")?;
                if !dsts.is_empty() {
                    self.fmt_result_list(f, dsts)?;
                    write!(f, " = ")?;
                }
                write!(f, "condition.signal %{condition}")?;
                fmt_span(f, *span)
            }
            Instr::EnterRegion { catches } => {
                write!(f, "  region.enter [")?;
                for (index, catch) in catches.iter().enumerate() {
                    if index != 0 {
                        write!(f, ", ")?;
                    }
                    match catch {
                        Catch::Tag { tag, target } => {
                            write!(f, "{} -> {target}", control_tag_name(*tag))?;
                        }
                        Catch::All { target } => write!(f, "all -> {target}")?,
                    }
                }
                writeln!(f, "]")
            }
            Instr::LeaveRegion => writeln!(f, "  region.leave"),
            Instr::CatchTarget { label, params } => {
                write!(f, "{label}(")?;
                for (index, param) in params.iter().enumerate() {
                    if index != 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "%{param}")?;
                }
                writeln!(f, "):")
            }
            Instr::Rethrow { exception, span } => {
                write!(f, "  rethrow %{exception}")?;
                fmt_span(f, *span)
            }
            Instr::PushExit { dst, span } => {
                write!(f, "  %{dst} = control.push-exit")?;
                fmt_span(f, *span)
            }
            Instr::CheckExit { token, span } => {
                write!(f, "  control.check-exit %{token}")?;
                fmt_span(f, *span)
            }
            Instr::Throw { tag, payload, span } => {
                write!(f, "  throw {} ", control_tag_name(*tag))?;
                self.fmt_result_list(f, payload)?;
                fmt_span(f, *span)
            }
        }
    }

    fn fmt_kind(&self, f: &mut fmt::Formatter<'_>, kind: ValueKind) -> fmt::Result {
        match kind {
            ValueKind::Any => write!(f, "any"),
            ValueKind::I64 => write!(f, "i64"),
            ValueKind::F64 => write!(f, "f64"),
            ValueKind::I32 => write!(f, "i32"),
            ValueKind::U32 => write!(f, "u32"),
            ValueKind::F32 => write!(f, "f32"),
            ValueKind::U64 => write!(f, "u64"),
            ValueKind::Bool => write!(f, "bool"),
            ValueKind::Char => write!(f, "char"),
            ValueKind::Position => write!(f, "position"),
            ValueKind::Aggregate => write!(f, "agg"),
            ValueKind::Exn => write!(f, "exn"),
            ValueKind::Str => write!(f, "str"),
            ValueKind::Array(ArrayKind::Str) => write!(f, "array(str)"),
            ValueKind::Array(ArrayKind::Any) => write!(f, "array(any)"),
            ValueKind::Function(Some(sig)) => {
                if let Some(signature) = self.callable_signature(sig) {
                    write!(f, "function(")?;
                    self.fmt_callable_signature(f, signature)?;
                    write!(f, ")")
                } else {
                    write!(f, "function#{}", sig.0)
                }
            }
            ValueKind::Function(None) => write!(f, "function"),
            ValueKind::Closure(Some(sig)) => {
                if let Some(signature) = self.callable_signature(sig) {
                    write!(f, "callable(")?;
                    self.fmt_callable_signature(f, signature)?;
                    write!(f, ")")
                } else {
                    write!(f, "callable#{}", sig.0)
                }
            }
            ValueKind::Closure(None) => write!(f, "callable"),
            ValueKind::Entry => write!(f, "entry"),
            ValueKind::Object(Some(class)) => {
                write!(f, "object(")?;
                self.fmt_class(f, class)?;
                write!(f, ")")
            }
            ValueKind::Object(None) => write!(f, "object"),
            ValueKind::ClassObject(Some(class)) => {
                write!(f, "class(")?;
                self.fmt_class(f, class)?;
                write!(f, ")")
            }
            ValueKind::ClassObject(None) => write!(f, "class"),
            ValueKind::GenericFunctionObject(Some(generic)) => {
                if let Some(generic_info) = self.runtime.generic(generic) {
                    write!(f, "generic({})", generic_info.name)
                } else {
                    write!(f, "generic#{}", generic.0)
                }
            }
            ValueKind::GenericFunctionObject(None) => write!(f, "generic"),
            ValueKind::MethodObject(Some(method)) => write!(f, "method#{}", method.0),
            ValueKind::MethodObject(None) => write!(f, "method"),
            ValueKind::SlotDescriptorObject => write!(f, "slot-descriptor"),
        }
    }

    fn fmt_callable_signature(
        &self,
        f: &mut fmt::Formatter<'_>,
        signature: &CallableSignature,
    ) -> fmt::Result {
        for (index, param) in signature.params.iter().enumerate() {
            if index != 0 {
                write!(f, ", ")?;
            }
            self.fmt_kind(f, *param)?;
        }
        write!(f, " -> ")?;
        self.fmt_kind_list(f, &signature.rets)
    }

    fn fmt_class(&self, f: &mut fmt::Formatter<'_>, class: sem::ClassId) -> fmt::Result {
        if let Some(class_info) = self.runtime.class(class) {
            write!(f, "{}", class_info.name)
        } else {
            write!(f, "class#{}", class.0)
        }
    }

    fn fmt_slot(
        &self,
        f: &mut fmt::Formatter<'_>,
        class: sem::ClassId,
        slot: sem::SlotId,
    ) -> fmt::Result {
        self.fmt_class(f, class)?;
        write!(f, ".")?;
        if let Some(slot_info) = self
            .runtime
            .classes
            .get(class.0 as usize)
            .and_then(|class_info| class_info.slots.get(slot.0 as usize))
        {
            write!(f, "{}", slot_info.name)
        } else {
            write!(f, "slot#{}", slot.0)
        }
    }

    fn fmt_arg_list(&self, f: &mut fmt::Formatter<'_>, args: &[Reg]) -> fmt::Result {
        write!(f, "(")?;
        for (index, arg) in args.iter().enumerate() {
            if index != 0 {
                write!(f, ", ")?;
            }
            write!(f, "%{arg}")?;
        }
        write!(f, ")")
    }

    fn fmt_result_list(&self, f: &mut fmt::Formatter<'_>, regs: &[Reg]) -> fmt::Result {
        match regs {
            [] => write!(f, "()"),
            [reg] => write!(f, "%{reg}"),
            _ => self.fmt_arg_list(f, regs),
        }
    }

    fn fmt_kind_list(&self, f: &mut fmt::Formatter<'_>, kinds: &[ValueKind]) -> fmt::Result {
        match kinds {
            [] => write!(f, "()"),
            [kind] => self.fmt_kind(f, *kind),
            _ => {
                write!(f, "(")?;
                for (index, kind) in kinds.iter().enumerate() {
                    if index != 0 {
                        write!(f, ", ")?;
                    }
                    self.fmt_kind(f, *kind)?;
                }
                write!(f, ")")
            }
        }
    }
}

/// Writes what a failing check signals, as ` else type-error.cast <circle>
/// at typing:def…:s0`.
fn fmt_type_error(
    f: &mut fmt::Formatter<'_>,
    runtime: &RuntimeLayout,
    type_error: &TypeErrorSite,
) -> fmt::Result {
    write!(
        f,
        " else {} {} at {}",
        type_error.kind.code(),
        type_error.expected.display(runtime),
        type_error.site
    )
}

fn fmt_span(f: &mut fmt::Formatter<'_>, span: Span) -> fmt::Result {
    if span.is_empty() {
        writeln!(f)
    } else {
        writeln!(f, " ; span {}..{}", span.start, span.end)
    }
}

fn fmt_quoted(f: &mut fmt::Formatter<'_>, value: &str) -> fmt::Result {
    write!(f, "\"")?;
    for ch in value.chars() {
        match ch {
            '\n' => write!(f, "\\n")?,
            '\t' => write!(f, "\\t")?,
            '"' => write!(f, "\\\"")?,
            '\\' => write!(f, "\\\\")?,
            ch => write!(f, "{ch}")?,
        }
    }
    write!(f, "\"")
}
