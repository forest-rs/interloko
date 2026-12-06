//! Type/class objects, `instance?`, casts/narrowing, `make`, and slot access.

use alloc::boxed::Box;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use crate::ast;
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::{AstNodeId, DefinitionId, DefinitionKind};
use crate::syntax::Span;
use interloko_model::types::{IntRange, Relation};

use super::*;

/// The hidden local `as` binds a boxed value to while it tests the value's
/// number class. Its name has a space, so source cannot name it.
pub(super) const AS_VALUE_LOCAL: &str = "as value";

/// The type an `as` converts or casts its value to.
#[derive(Copy, Clone, Debug)]
pub(super) enum AsTarget {
    /// A class, as `as(<double-float>, x)` names.
    Class(ClassId),
    /// `<i32>` or `<u32>`.
    Limited(LimitedInteger),
    /// `limited(<integer>, ...)`, or every `<integer>` for `None`.
    Range(Option<IntRange>),
}

impl Lowering {
    /// Lowers a call of the kernel's `make`: `make(<class>, slot: value,
    /// ...)`, whose one positional argument is the class.
    pub(super) fn lower_make_call(
        &mut self,
        ctx: &mut FunctionContext,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        let [class] = args else {
            for arg in args {
                let _ = self.lower_expr(ctx, arg);
            }
            for keyword in keywords {
                let _ = self.lower_expr(ctx, &keyword.value);
            }
            ctx.diagnostics
                .push(Self::arity_mismatch("make", 1, args.len(), span));
            return Expr::Error { span };
        };
        self.lower_make_object(ctx, class, keywords, span)
    }

    /// Lowers a call of the kernel's `as`: `as(type, value)`, whose type is
    /// written, or `as(<string-position>, s, n)`, the position at byte
    /// offset `n` of `s`.
    pub(super) fn lower_as_call(
        &mut self,
        ctx: &mut FunctionContext,
        args: &[ast::Expr],
        span: Span,
    ) -> Expr {
        if let [target, string, offset] = args
            && matches!(target, ast::Expr::ClassName { class_name, .. } if class_name == "<string-position>")
        {
            let args = vec![self.lower_expr(ctx, string), self.lower_expr(ctx, offset)];
            return self.lower_text_call(
                ctx,
                ast::POSITION_FROM_OFFSET,
                &[TextFunction::PositionFromOffset],
                args,
                span,
            );
        }
        let [target, value] = args else {
            for arg in args {
                let _ = self.lower_expr(ctx, arg);
            }
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::AstInvalidCast)
                    .with_arg(DiagnosticArg::unsigned("expected_count", 2))
                    .with_arg(DiagnosticArg::unsigned(
                        "actual_count",
                        u64::try_from(args.len()).unwrap_or(u64::MAX),
                    )),
            );
            return Expr::Error { span };
        };
        let Some(target) = self.written_type(ctx, target) else {
            let _ = self.lower_expr(ctx, value);
            ctx.diagnostics
                .push(Diagnostic::error(span, DiagnosticCode::AstInvalidCast));
            return Expr::Error { span };
        };
        self.lower_cast(ctx, value, &target, span)
    }

    /// The type `arg`, an argument of the kernel's `as` or `instance?`,
    /// writes: a type name, or a `limited(...)` type literal while no
    /// binding or definition of the program takes `limited`. Any other
    /// argument computes a type object.
    pub(super) fn written_type(
        &self,
        ctx: &FunctionContext,
        arg: &ast::Expr,
    ) -> Option<ast::TypeExpr> {
        match arg {
            ast::Expr::ClassName {
                class_name, span, ..
            } => Some(ast::TypeExpr::Named {
                name: class_name.clone(),
                span: *span,
            }),
            ast::Expr::TypeLiteral { target, .. }
                if !self.binding_or_definition(ctx, "limited") =>
            {
                Some(target.clone())
            }
            _ => None,
        }
    }

    /// Lowers the type `target` written as a value: a type object.
    pub(super) fn lower_type_literal(
        &mut self,
        ctx: &mut FunctionContext,
        target: &ast::TypeExpr,
        span: Span,
    ) -> Expr {
        match self.resolve_type_annotation_detail_in_context(ctx, target) {
            ResolvedType {
                kind: ValueKind::I64,
                range,
                ..
            } => self.lower_type_object(
                TypeObject::limited(range.unwrap_or(IntRange::INTEGER)),
                span,
            ),
            _ => Expr::Error { span },
        }
    }

    /// Lowers `limited(...)`, written as a type, while a binding or
    /// definition of the program takes `limited`: a call of it with the
    /// base type and the bounds as written. A bound that is not an
    /// `<integer>` literal is reported, since only the type kept it.
    pub(super) fn lower_shadowed_type_literal(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        target: &ast::TypeExpr,
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let ast::TypeExpr::Limited(limited) = target else {
            return Expr::Error { span };
        };
        let as_value = |target: &ast::TypeExpr| match target {
            ast::TypeExpr::Named { name, span } => ast::Expr::ClassName {
                id,
                class_name: name.clone(),
                span: *span,
            },
            target => ast::Expr::TypeLiteral {
                id,
                target: target.clone(),
                span: target.span(),
            },
        };
        let args = vec![as_value(&limited.base)];
        let mut keywords = Vec::new();
        for option in &limited.options {
            let Some(value) = option.value else {
                ctx.diagnostics.push(
                    Diagnostic::error(option.span, DiagnosticCode::LimitedTypeBound)
                        .with_arg(DiagnosticArg::text("option", option.keyword.clone()))
                        .with_arg(DiagnosticArg::text("bound", option.text.clone())),
                );
                return Expr::Error { span };
            };
            keywords.push(ast::KeywordArg {
                id,
                name: option.keyword.clone(),
                value: ast::Expr::Number {
                    id,
                    value,
                    span: option.span,
                },
                span: option.span,
            });
        }
        self.lower_named_call(ctx, id, "limited", &args, &keywords, expected_results, span)
    }

    /// The type object `object`, of the built-in class `<limited-integer>`.
    pub(super) fn lower_type_object(&self, object: TypeObject, span: Span) -> Expr {
        match self.builtin_value_class(BuiltinValueClass::LimitedIntegerType) {
            Some(class) => Expr::TypeObject {
                object,
                class,
                span,
            },
            None => Expr::Error { span },
        }
    }

    pub(super) fn lower_class_object(
        &self,
        ctx: &mut FunctionContext,
        class_name: &str,
        span: Span,
    ) -> Expr {
        let Some(class) = self.resolve_class(class_name) else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnresolvedClass)
                    .with_arg(DiagnosticArg::text("class", class_name)),
            );
            return Expr::Error { span };
        };
        Expr::ClassObject {
            class: class.id,
            span,
        }
    }

    pub(super) fn lower_class_of(
        &self,
        ctx: &mut FunctionContext,
        object: Expr,
        span: Span,
    ) -> Expr {
        let class = match self.value_kind_class(self.expr_kind(&object)) {
            Some(class) => class,
            None if self.expr_kind(&object) == ValueKind::Error => return Expr::Error { span },
            None => {
                ctx.diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::ClassOfTypeMismatch).with_arg(
                        DiagnosticArg::text("actual", self.kind_name(self.expr_kind(&object))),
                    ),
                );
                return Expr::Error { span };
            }
        };
        Expr::ClassOf {
            object: Box::new(object),
            class,
            span,
        }
    }

    pub(super) fn lower_instance_of(
        &mut self,
        ctx: &mut FunctionContext,
        value: &ast::Expr,
        target: &ast::TypeExpr,
        span: Span,
    ) -> Expr {
        // A limited type's members are `<integer>`s in its range.
        let range = match target {
            ast::TypeExpr::Named { name, .. } => {
                LimitedInteger::from_name(name).map(IntRange::from)
            }
            target => match self.resolve_type_annotation_detail_in_context(ctx, target) {
                ResolvedType {
                    kind: ValueKind::I64,
                    range,
                    ..
                } => Some(range.unwrap_or(IntRange::INTEGER)),
                _ => {
                    let _ = self.lower_expr(ctx, value);
                    return Expr::Error { span };
                }
            },
        };
        let integer = ast::TypeExpr::Named {
            name: BuiltinValueClass::Integer.name().into(),
            span: target.span(),
        };
        if let Some(range) = range {
            return match self.lower_instance_of(ctx, value, &integer, span) {
                Expr::InstanceOf { value, .. } => Expr::InstanceOfLimited {
                    site: SiteId::PENDING,
                    value,
                    range,
                    span,
                },
                other => other,
            };
        }
        let ast::TypeExpr::Named {
            name: class_name, ..
        } = target
        else {
            return Expr::Error { span };
        };
        let Some(class) = self.resolve_class(class_name) else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnresolvedClass)
                    .with_arg(DiagnosticArg::text("class", class_name)),
            );
            return Expr::Error { span };
        };
        let class_id = class.id;
        let value = self.lower_expr(ctx, value);
        if let Some(actual) = self.value_kind_class(self.expr_kind(&value))
            && !self.classes_may_overlap(actual, class_id)
        {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::InstanceOfImpossible)
                    .with_arg(DiagnosticArg::text(
                        "actual",
                        self.kind_name(ValueKind::Object(actual)),
                    ))
                    .with_arg(DiagnosticArg::text(
                        "expected",
                        self.kind_name(ValueKind::Object(class_id)),
                    )),
            );
        }
        Expr::InstanceOf {
            site: SiteId::PENDING,
            value: Box::new(value),
            class: class_id,
            conversion: false,
            span,
        }
    }

    pub(super) fn lower_cast(
        &mut self,
        ctx: &mut FunctionContext,
        value: &ast::Expr,
        target: &ast::TypeExpr,
        span: Span,
    ) -> Expr {
        let class_name = match target {
            ast::TypeExpr::Named { name, .. } => name.as_str(),
            target => {
                let resolved = self.resolve_type_annotation_detail_in_context(ctx, target);
                let value = self.lower_expr(ctx, value);
                if resolved.kind != ValueKind::I64 {
                    return Expr::Error { span };
                }
                return self.cast_boxed(ctx, value, AsTarget::Range(resolved.range), span);
            }
        };
        if let Some(limited) = LimitedInteger::from_name(class_name) {
            let value = self.lower_expr(ctx, value);
            return self.cast_boxed(ctx, value, AsTarget::Limited(limited), span);
        }
        let Some(class) = self.resolve_class(class_name) else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnresolvedClass)
                    .with_arg(DiagnosticArg::text("class", class_name)),
            );
            return Expr::Error { span };
        };
        let class_id = class.id;
        let value = self.lower_expr(ctx, value);
        self.cast_boxed(ctx, value, AsTarget::Class(class_id), span)
    }

    /// Lowers `as(target, value)`. A conversion depends on the value's
    /// class, as Dylan's `as` does, so when `value` is a boxed `<object>`
    /// and `target` converts from other classes, `as` tests the value's
    /// class at run time and converts it from there by the rules it applies
    /// when the class is known: to a number type, an `<integer>`, a
    /// `<double-float>` and a `<single-float>` each convert; to `<string>`,
    /// a `<character>`, a `<symbol>` and a `<string-builder>`; to
    /// `<symbol>`, a `<string>`. Any other value is cast, which signals
    /// `type-error.cast`. The tests are ordinary `instance?` tests on a
    /// hidden local, so typing decides the ones it can, and lowering keeps
    /// only the conversion that can run.
    pub(super) fn cast_boxed(
        &mut self,
        ctx: &mut FunctionContext,
        value: Expr,
        target: AsTarget,
        span: Span,
    ) -> Expr {
        let target_kind = match target {
            AsTarget::Class(class) => self.kind_for_builtin_class(class),
            AsTarget::Limited(_) | AsTarget::Range(_) => Some(ValueKind::I64),
        };
        let sources: &[BuiltinValueClass] = match target_kind {
            Some(kind) if NumericKind::of(kind).is_some() => &[
                BuiltinValueClass::SingleFloat,
                BuiltinValueClass::DoubleFloat,
                BuiltinValueClass::Integer,
            ],
            Some(ValueKind::String(_)) => &[
                BuiltinValueClass::StringBuilder,
                BuiltinValueClass::Symbol,
                BuiltinValueClass::Character,
            ],
            Some(ValueKind::Symbol(_)) => &[BuiltinValueClass::String],
            _ => &[],
        };
        if sources.is_empty() || self.expr_kind(&value) != ValueKind::Any {
            return self.cast_to(ctx, value, target, span);
        }
        let scope = ctx.scope_start();
        let local = ctx.add_local(
            DefinitionId::new(
                self.source_file,
                DefinitionKind::Local,
                AS_VALUE_LOCAL,
                &format!("as:{}:{}", span.start, span.end),
            ),
            AS_VALUE_LOCAL.into(),
            ValueKind::Any,
            None,
            span,
        );
        ctx.hide_locals_from(scope);
        let boxed = Expr::Local {
            local,
            result_kind: ValueKind::Any,
            callable_signature: None,
            span,
        };
        // Anything else is cast, and fails unless it is of the target.
        let mut chain = self.cast_to(ctx, boxed.clone(), target, span);
        for kind in sources.iter().copied() {
            let Some(class) = self.builtin_value_class(kind) else {
                continue;
            };
            let condition = Expr::InstanceOf {
                site: SiteId::PENDING,
                value: Box::new(boxed.clone()),
                class,
                conversion: true,
                span,
            };
            let Some(refinement) = self.true_branch_refinement(&condition) else {
                continue;
            };
            let number = Expr::Local {
                local,
                result_kind: refinement.kind,
                callable_signature: None,
                span,
            };
            let converted = self.cast_to(ctx, number, target, span);
            chain = Expr::If {
                condition: Box::new(condition),
                refinement: Some(refinement),
                then_branch: Box::new(converted),
                else_branch: Box::new(chain),
                span,
            };
        }
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(Let {
                    local,
                    locals: vec![local],
                    value,
                    span,
                })],
                result: chain,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Lowers `as(target, value)` by `value`'s static kind.
    pub(super) fn cast_to(
        &mut self,
        ctx: &mut FunctionContext,
        value: Expr,
        target: AsTarget,
        span: Span,
    ) -> Expr {
        match target {
            AsTarget::Class(class) => self.cast_to_class(ctx, value, class, span),
            AsTarget::Limited(limited) => self.cast_to_limited(ctx, value, limited, span),
            AsTarget::Range(range) => self.cast_to_range(ctx, value, range, span),
        }
    }

    /// Lowers `as(<i32>, x)` or `as(<u32>, x)`: a checked conversion from
    /// any number (exact for floats, in range for integers), or a checked
    /// cast to `<integer>` followed by that conversion.
    pub(super) fn cast_to_limited(
        &mut self,
        ctx: &mut FunctionContext,
        value: Expr,
        limited: LimitedInteger,
        span: Span,
    ) -> Expr {
        let to = NumericKind::of(limited_integer_kind(limited)).unwrap_or(NumericKind::Integer);
        let value = match NumericKind::of(self.expr_kind(&value)) {
            Some(from) if from == to => return value,
            Some(_) => value,
            None => {
                let Some(integer) = self.builtin_value_class(BuiltinValueClass::Integer) else {
                    return Expr::Error { span };
                };
                match self.cast_to_class(ctx, value, integer, span) {
                    error @ Expr::Error { .. } => return error,
                    integer => integer,
                }
            }
        };
        Expr::Convert {
            site: SiteId::PENDING,
            to,
            value: Box::new(value),
            explicit: true,
            span,
        }
    }

    /// Lowers `as(limited(<integer>, ...), x)`: `x` as an `<integer>`, as
    /// `as(<integer>, x)` would give it, checked to be in `range` (`None`
    /// for every `<integer>`).
    pub(super) fn cast_to_range(
        &mut self,
        ctx: &mut FunctionContext,
        value: Expr,
        range: Option<IntRange>,
        span: Span,
    ) -> Expr {
        let value = match self.expr_kind(&value) {
            ValueKind::I64 | ValueKind::I32 | ValueKind::U32 | ValueKind::Error => value,
            _ => {
                let Some(integer) = self.builtin_value_class(BuiltinValueClass::Integer) else {
                    return Expr::Error { span };
                };
                match self.cast_to_class(ctx, value, integer, span) {
                    error @ Expr::Error { .. } => return error,
                    integer => integer,
                }
            }
        };
        match range {
            Some(range) => Expr::CheckRange {
                value: Box::new(value),
                range,
                site: SiteId::PENDING,
                explicit: true,
                span,
            },
            None => {
                let from = NumericKind::of(self.expr_kind(&value)).unwrap_or(NumericKind::Integer);
                promote_operand(value, from, NumericKind::Integer)
            }
        }
    }

    pub(super) fn cast_to_class(
        &mut self,
        ctx: &mut FunctionContext,
        value: Expr,
        class_id: ClassId,
        span: Span,
    ) -> Expr {
        // A `<character>` and its scalar value convert both ways: to an
        // `<integer>` always, and back when the integer is a scalar value.
        let target = self.kind_for_builtin_class(class_id);
        match (self.expr_kind(&value), target) {
            (ValueKind::Char, Some(ValueKind::I64)) => {
                return Expr::IntrinsicCall {
                    intrinsic: Intrinsic::CharToInteger,
                    args: vec![value],
                    result_kind: ValueKind::I64,
                    span,
                };
            }
            (ValueKind::I64 | ValueKind::I32 | ValueKind::U32, Some(ValueKind::Char)) => {
                return Expr::IntrinsicCall {
                    intrinsic: Intrinsic::Text(TextFunction::CharacterFromInteger),
                    args: vec![value],
                    result_kind: ValueKind::Char,
                    span,
                };
            }
            // A character, a builder's text or a symbol's name becomes a
            // `<string>`.
            (actual, Some(ValueKind::String(class))) => {
                let builder = self.builtin_value_class(BuiltinValueClass::StringBuilder);
                let symbol = self.builtin_value_class(BuiltinValueClass::Symbol);
                let function = match actual {
                    ValueKind::Char => Some(TextFunction::CharacterToString),
                    ValueKind::Object(object) if Some(object) == builder => {
                        Some(TextFunction::BuilderToString)
                    }
                    ValueKind::Symbol(_) => Some(TextFunction::SymbolToString),
                    // A boxed symbol `instance?` narrowed.
                    ValueKind::Object(object) if Some(object) == symbol => {
                        Some(TextFunction::SymbolToString)
                    }
                    _ => None,
                };
                if let Some(function) = function {
                    return Expr::IntrinsicCall {
                        intrinsic: Intrinsic::Text(function),
                        args: vec![value],
                        result_kind: ValueKind::String(class),
                        span,
                    };
                }
            }
            // A string names the symbol it interns; a boxed one `instance?`
            // narrowed is an object of the string class.
            (ValueKind::String(_), Some(ValueKind::Symbol(class))) => {
                return Expr::IntrinsicCall {
                    intrinsic: Intrinsic::Text(TextFunction::StringToSymbol),
                    args: vec![value],
                    result_kind: ValueKind::Symbol(class),
                    span,
                };
            }
            (ValueKind::Object(object), Some(ValueKind::Symbol(class)))
                if Some(object) == self.builtin_value_class(BuiltinValueClass::String) =>
            {
                return Expr::IntrinsicCall {
                    intrinsic: Intrinsic::Text(TextFunction::StringToSymbol),
                    args: vec![value],
                    result_kind: ValueKind::Symbol(class),
                    span,
                };
            }
            _ => {}
        }
        if let Some(from) = NumericKind::of(self.expr_kind(&value))
            && let Some(to) = self
                .kind_for_builtin_class(class_id)
                .and_then(NumericKind::of)
            && from != to
        {
            return Expr::Convert {
                site: SiteId::PENDING,
                to,
                value: Box::new(value),
                explicit: true,
                span,
            };
        }
        if let Some(actual) = self.value_kind_class(self.expr_kind(&value))
            && !self.classes_may_overlap(actual, class_id)
        {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::CastImpossible)
                    .with_arg(DiagnosticArg::text(
                        "actual",
                        self.kind_name(ValueKind::Object(actual)),
                    ))
                    .with_arg(DiagnosticArg::text(
                        "expected",
                        self.kind_name(ValueKind::Object(class_id)),
                    )),
            );
        }
        Expr::Cast {
            site: SiteId::PENDING,
            value: Box::new(value),
            class: class_id,
            explicit: true,
            span,
        }
    }

    /// `value` where it meets a declared `expected` kind, and callable
    /// `signature` when it has one, as Dylan has it:
    /// as it is when its kind already holds, or wrapped in an inserted
    /// check when it may hold at run time. A value that never can is left
    /// as it is, for the caller to report.
    ///
    /// The check is an implicit cast to the class `expected` names, which
    /// signals a `<type-error>` with a `use-value` restart as `as` does and
    /// unboxes a scalar on the way. It narrows only: a value whose class is
    /// a superclass of the declared one, an `<object>` among them, may be
    /// an instance of it, while one of a disjoint class never is. Soft
    /// typing records the check like any other, proves it away when it can,
    /// and holds a strict definition to proving it.
    pub(super) fn narrow(
        &self,
        value: Expr,
        expected: ValueKind,
        signature: Option<&CallableSignature>,
    ) -> Expr {
        let actual = self.expr_kind(&value);
        if self.kinds_match(expected, actual) {
            return value;
        }
        // A value that may be one of a union's is checked against it; one
        // that never can be is left for the caller to report.
        if let ValueKind::Union(union) = expected {
            if !self.union_may_hold(expected, actual) {
                return value;
            }
            let span = value.span();
            return Expr::CheckUnion {
                value: Box::new(value),
                union,
                site: SiteId::PENDING,
                span,
            };
        }
        let Some(class) = self.implicit_cast_class(expected, actual, signature) else {
            return value;
        };
        let span = value.span();
        Expr::Cast {
            value: Box::new(value),
            class,
            site: SiteId::PENDING,
            explicit: false,
            span,
        }
    }

    /// Whether `expected` is a union some value of kind `actual` may be one
    /// of, so a check where the value meets it may pass.
    pub(super) fn union_may_hold(&self, expected: ValueKind, actual: ValueKind) -> bool {
        if !matches!(expected, ValueKind::Union(_)) {
            return false;
        }
        let unions = self.unions.borrow();
        kind_type_in(&self.classes, &unions, actual).relate(
            &kind_type_in(&self.classes, &unions, expected),
            &ClassTable(&self.classes),
        ) != Relation::Never
    }

    /// Narrows each of `args` to the parameter kind it meets; see
    /// [`Self::narrow`].
    pub(super) fn narrow_args(
        &self,
        args: &mut [Expr],
        kinds: &[ValueKind],
        sigs: &[Option<CallableSignature>],
    ) {
        for (index, (arg, expected)) in args.iter_mut().zip(kinds).enumerate() {
            let value = core::mem::replace(arg, Expr::Error { span: arg.span() });
            let signature = sigs.get(index).and_then(Option::as_ref);
            *arg = self.narrow(value, *expected, signature);
        }
    }

    /// Narrows each of `args` to the type its generic parameter declares,
    /// if any; see [`Self::narrow`].
    pub(super) fn narrow_generic_args(&self, args: &mut [Expr], declared: &[Option<ValueKind>]) {
        for (arg, declared) in args.iter_mut().zip(declared) {
            let Some(expected) = *declared else {
                continue;
            };
            if self.generic_argument_matches(expected, self.expr_kind(arg)) {
                continue;
            }
            let value = core::mem::replace(arg, Expr::Error { span: arg.span() });
            *arg = self.narrow(value, expected, None);
        }
    }

    /// Narrows the values `value` produces to the `expected` kinds they
    /// meet, each on its own; see [`Self::narrow`]. Values of another count
    /// are left for the caller to report.
    pub(super) fn narrow_results(
        &self,
        ctx: &mut FunctionContext,
        value: Expr,
        expected: &[ValueKind],
        sigs: &[Option<CallableSignature>],
        tag: &str,
    ) -> Expr {
        // A result of more values than declared keeps the first.
        let value = self.take_values(ctx, value, expected.len());
        let actual = self.expr_kinds(&value);
        if actual.len() != expected.len() {
            return value;
        }
        let sig = |index: usize| sigs.get(index).and_then(Option::as_ref);
        if let [expected] = expected {
            return self.narrow(value, *expected, sig(0));
        }
        let checks = actual
            .iter()
            .zip(expected)
            .enumerate()
            .map(|(index, (actual, expected))| {
                if let ValueKind::Union(union) = expected
                    && !self.kinds_match(*expected, *actual)
                {
                    return CallableResultCheck::Union(*union);
                }
                match (!self.kinds_match(*expected, *actual))
                    .then(|| self.implicit_cast_class(*expected, *actual, sig(index)))
                    .flatten()
                {
                    Some(class) => CallableResultCheck::Narrow {
                        from: *actual,
                        class,
                        range: None,
                    },
                    None => CallableResultCheck::Trusted(*actual),
                }
            })
            .collect::<Vec<_>>();
        if checks
            .iter()
            .all(|check| matches!(check, CallableResultCheck::Trusted(_)))
        {
            return value;
        }
        let kinds = checks
            .iter()
            .map(|check| match check {
                CallableResultCheck::Narrow { class, .. } => self
                    .kind_for_builtin_class(*class)
                    .unwrap_or(ValueKind::Object(*class)),
                CallableResultCheck::Union(union) => ValueKind::Union(*union),
                check => check.wire_kind(),
            })
            .collect::<Vec<_>>();
        let sigs = self.expr_result_callable_signatures(&value);
        let span = value.span();
        self.check_values(ctx, value, &checks, &kinds, &sigs, tag, span)
    }

    /// `receiver` of the slot accessor `name`, cast to the one class that
    /// declares an accessor of that name when the receiver's own type does
    /// not have it but may be an instance of that class, as a send of the
    /// accessor would find its only method; see [`Self::narrow`].
    pub(super) fn narrow_receiver(&self, receiver: Expr, name: &str) -> Expr {
        let actual = self.expr_kind(&receiver);
        let known = self.value_kind_class(actual).and_then(|class| {
            self.classes.get(class.0 as usize).filter(|class| {
                class
                    .effective_slots
                    .iter()
                    .any(|slot| slot.accessor.name == name || slot.name == name)
            })
        });
        if known.is_some() {
            return receiver;
        }
        let mut owners = self.classes.iter().filter(|class| {
            class
                .direct_slots
                .iter()
                .any(|slot| slot.accessor.name == name || slot.name == name)
        });
        let (Some(owner), None) = (owners.next(), owners.next()) else {
            return receiver;
        };
        self.narrow(receiver, ValueKind::Object(owner.id), None)
    }

    /// The class an implicit cast from `actual` to `expected` checks, when
    /// one may succeed: `expected` names a class whose values have a single
    /// representation, and that class is a proper subclass of `actual`'s.
    /// A limited integer has its own conversions, and a callable `signature`
    /// is more than a class a run-time cast could check, so neither is one.
    pub(super) fn implicit_cast_class(
        &self,
        expected: ValueKind,
        actual: ValueKind,
        signature: Option<&CallableSignature>,
    ) -> Option<ClassId> {
        if signature.is_some() {
            return None;
        }
        let target = match expected {
            ValueKind::Object(class)
            | ValueKind::String(class)
            | ValueKind::Symbol(class)
            | ValueKind::Vector(class) => class,
            ValueKind::I64
            | ValueKind::F64
            | ValueKind::F32
            | ValueKind::Bool
            | ValueKind::Char
            | ValueKind::Position
            | ValueKind::Callable => self.value_kind_class(expected)?,
            ValueKind::Any
            | ValueKind::Error
            | ValueKind::I32
            | ValueKind::U32
            | ValueKind::ClassObject(_)
            | ValueKind::GenericFunctionObject(_)
            | ValueKind::MethodObject(_)
            | ValueKind::SlotDescriptorObject { .. }
            | ValueKind::KnownCallable(_)
            | ValueKind::Union(_) => return None,
        };
        // A union check's value is a boxed `<object>`.
        let source = match actual {
            ValueKind::Any | ValueKind::Union(_) => OBJECT_CLASS_ID,
            ValueKind::Error => return None,
            actual => self.value_kind_class(actual)?,
        };
        (target != source && self.is_same_or_subclass(target, source)).then_some(target)
    }

    /// Lowers `make` of a built-in collection class: `make(<vector>, size:
    /// n, fill: x)` and `make(<stretchy-vector>, ...)`, whose `size:` is 0
    /// and `fill:` `#f` when absent, and `make(<table>)`, which takes no
    /// keywords. A size below 0 or past
    /// [`interloko_runtime::MAX_VECTOR_SIZE`] signals a
    /// `type-error.range`.
    pub(super) fn lower_make_collection(
        &mut self,
        ctx: &mut FunctionContext,
        make: Intrinsic,
        class_name: &str,
        fields: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        let keywords: &[&str] = match make {
            Intrinsic::MakeTable => &[],
            _ => &["size", "fill"],
        };
        let mut size = None;
        let mut fill = None;
        for field in fields {
            let slot = match field.name.as_str() {
                "size" if keywords.contains(&"size") => &mut size,
                "fill" if keywords.contains(&"fill") => &mut fill,
                _ => {
                    ctx.diagnostics.push(
                        Diagnostic::error(field.span, DiagnosticCode::UnknownInitKeyword)
                            .with_arg(DiagnosticArg::text("class", class_name))
                            .with_arg(DiagnosticArg::text("keyword", format!("{}:", field.name))),
                    );
                    continue;
                }
            };
            if slot.is_some() {
                ctx.diagnostics.push(
                    Diagnostic::error(field.span, DiagnosticCode::DuplicateInitKeyword)
                        .with_arg(DiagnosticArg::text("keyword", format!("{}:", field.name))),
                );
                continue;
            }
            *slot = Some(self.lower_expr_expected(ctx, &field.value, None));
        }
        if make == Intrinsic::MakeTable {
            return self.checked_intrinsic_call(ctx, make, "make", Vec::new(), span);
        }
        let size = size.unwrap_or(Expr::ConstI64 { value: 0, span });
        let size = self.limit_value(
            size,
            ValueKind::I64,
            Some(IntRange {
                min: Some(0),
                max: i64::try_from(interloko_runtime::MAX_VECTOR_SIZE).ok(),
            }),
        );
        let fill = fill.unwrap_or(Expr::ConstBool { value: false, span });
        self.checked_intrinsic_call(ctx, make, "make", vec![size, fill], span)
    }

    pub(super) fn lower_make_object(
        &mut self,
        ctx: &mut FunctionContext,
        class_expr: &ast::Expr,
        fields: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        let class_expr = self.lower_expr(ctx, class_expr);
        let class_id = match self.expr_kind(&class_expr) {
            ValueKind::ClassObject(class_id) => class_id,
            ValueKind::Error => return Expr::Error { span },
            _ => {
                ctx.diagnostics.push(
                    Diagnostic::error(
                        class_expr.span(),
                        DiagnosticCode::MakeClassArgumentTypeMismatch,
                    )
                    .with_arg(DiagnosticArg::text(
                        "actual",
                        self.kind_name(self.expr_kind(&class_expr)),
                    )),
                );
                return Expr::Error { span };
            }
        };
        let Some(class) = self.classes.get(class_id.0 as usize) else {
            return Expr::Error { span };
        };
        // The builder is the one kernel class `make` creates: it takes no
        // keywords and starts empty.
        if class.origin
            == (ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::StringBuilder,
            })
        {
            if let Some(field) = fields.first() {
                ctx.diagnostics
                    .push(Self::unexpected_keyword("make", field));
                return Expr::Error { span };
            }
            return self.checked_intrinsic_call(
                ctx,
                Intrinsic::Text(TextFunction::MakeBuilder),
                "make",
                Vec::new(),
                span,
            );
        }
        let class_name = class.name.clone();
        let class_origin = class.origin;
        let effective_slots = class.effective_slots.clone();
        let initialization_plan = class.initialization_plan.clone();
        if matches!(class_origin, ClassOrigin::HostBacked { .. }) {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::HostBackedMake)
                    .with_arg(DiagnosticArg::text("class", class_name.clone())),
            );
            return Expr::Error { span };
        }
        if let ClassOrigin::BuiltinValue { kind } = class_origin
            && let Some(make) = Self::collection_maker(kind)
            && matches!(class_expr, Expr::ClassObject { .. })
        {
            return self.lower_make_collection(ctx, make, &class_name, fields, span);
        }
        if matches!(class_origin, ClassOrigin::BuiltinValue { .. }) {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::BuiltinValueMake)
                    .with_arg(DiagnosticArg::text("class", class_name.clone())),
            );
            return Expr::Error { span };
        }

        let mut init_args = Vec::new();
        for field in fields {
            if init_args
                .iter()
                .any(|arg: &InitArg| arg.keyword == field.name)
            {
                ctx.diagnostics.push(
                    Diagnostic::error(field.span, DiagnosticCode::DuplicateInitKeyword)
                        .with_arg(DiagnosticArg::text("keyword", format!("{}:", field.name))),
                );
                continue;
            }
            let Some(slot) = effective_slots
                .iter()
                .find(|slot| slot.init_keyword == field.name)
            else {
                ctx.diagnostics.push(
                    Diagnostic::error(field.span, DiagnosticCode::UnknownInitKeyword)
                        .with_arg(DiagnosticArg::text("class", class_name.clone()))
                        .with_arg(DiagnosticArg::text("keyword", format!("{}:", field.name))),
                );
                continue;
            };
            let value = self
                .lower_method_against(ctx, &field.value, slot.callable_signature.as_ref())
                .unwrap_or_else(|| self.lower_expr(ctx, &field.value));
            let value = adapt_literal(value, Some(core::slice::from_ref(&slot.kind)));
            let value = self.narrow(value, slot.kind, slot.callable_signature.as_ref());
            let value_kind = self.expr_kind(&value);
            if !self.kinds_match(slot.kind, value_kind) {
                ctx.diagnostics.push(
                    Diagnostic::error(field.span, DiagnosticCode::SlotInitializerTypeMismatch)
                        .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                        .with_arg(DiagnosticArg::text("expected", self.kind_name(slot.kind)))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(value_kind))),
                );
            } else if let Some(expected) = &slot.callable_signature {
                ctx.diagnostics.extend(self.callable_value_diagnostic(
                    field.span,
                    expected,
                    value_kind,
                    self.expr_callable_signature(&value).as_ref(),
                    |expected, actual| {
                        Diagnostic::error(field.span, DiagnosticCode::SlotInitializerTypeMismatch)
                            .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                            .with_arg(DiagnosticArg::text("expected", expected))
                            .with_arg(DiagnosticArg::text("actual", actual))
                    },
                ));
            }
            init_args.push(InitArg {
                keyword: field.name.clone(),
                slot: slot.id,
                value: self.limit_value(value, slot.kind, slot.range),
                span: field.span,
            });
        }

        let mut resolved = Vec::new();
        for step in &initialization_plan.steps {
            let slot = &effective_slots[step.slot.0 as usize];
            if let Some(arg) = init_args.iter().find(|arg| arg.slot == step.slot) {
                resolved.push(FieldInit {
                    slot: step.slot,
                    value: arg.value.clone(),
                    source: FieldInitSource::Explicit,
                    span: arg.span,
                });
            } else {
                if let Some(init_value) = &slot.init_value {
                    resolved.push(FieldInit {
                        slot: step.slot,
                        value: init_value.clone(),
                        source: FieldInitSource::Default,
                        span: init_value.span(),
                    });
                } else if step.required_init_keyword {
                    ctx.diagnostics.push(
                        Diagnostic::error(span, DiagnosticCode::MissingRequiredInitKeyword)
                            .with_arg(DiagnosticArg::text(
                                "keyword",
                                format!("{}:", slot.init_keyword),
                            ))
                            .with_arg(DiagnosticArg::text("slot", slot.name.clone())),
                    );
                } else {
                    ctx.diagnostics.push(
                        Diagnostic::error(span, DiagnosticCode::MissingSlotInitializer)
                            .with_arg(DiagnosticArg::text("slot", slot.name.clone())),
                    );
                }
            }
        }

        // Only a class literal names its class exactly; any other class
        // value (`class-of(x)`, a parameter, a local) may name a subclass of
        // its bound, which is the class `make` must allocate.
        if !matches!(class_expr, Expr::ClassObject { .. }) {
            return Expr::MakeRuntimeClass {
                class: Box::new(class_expr),
                bound: class_id,
                candidates: self.make_candidates(class_id, &init_args),
                init_args,
                span,
            };
        }
        if self
            .classes
            .get(class_id.0 as usize)
            .is_some_and(|class| class.is_abstract)
        {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::AbstractClassMake)
                    .with_arg(DiagnosticArg::text("class", class_name)),
            );
            return Expr::Error { span };
        }
        Expr::MakeObject {
            class: Box::new(class_expr),
            class_id,
            init_args,
            fields: resolved,
            span,
        }
    }

    /// Returns every class a `make` on a class value bounded by `bound` may
    /// allocate, each with the defaults that complete `init_args` for it.
    ///
    /// Subclasses keep their superclass's effective slots, in order, as a
    /// prefix, so an init argument resolved against `bound` fills the same
    /// slot id in every candidate. Built-in value and host-backed classes
    /// cannot be made and are never candidates, and neither are abstract
    /// classes, which have no direct instances: a class value naming one
    /// traps as one outside the candidates does.
    pub(super) fn make_candidates(
        &self,
        bound: ClassId,
        init_args: &[InitArg],
    ) -> Vec<MakeCandidate> {
        self.classes
            .iter()
            .filter(|class| {
                matches!(class.origin, ClassOrigin::Native | ClassOrigin::ObjectRoot)
                    && !class.is_abstract
                    && self.is_same_or_subclass(class.id, bound)
            })
            .map(|class| {
                let mut defaults = Vec::new();
                let mut missing_keyword = None;
                for step in &class.initialization_plan.steps {
                    if init_args.iter().any(|arg| arg.slot == step.slot) {
                        continue;
                    }
                    let Some(slot) = class.effective_slots.get(step.slot.0 as usize) else {
                        continue;
                    };
                    match &slot.init_value {
                        Some(init_value) => defaults.push(FieldInit {
                            slot: step.slot,
                            value: init_value.clone(),
                            source: FieldInitSource::Default,
                            span: init_value.span(),
                        }),
                        None => {
                            missing_keyword
                                .get_or_insert_with(|| format!("{}:", slot.init_keyword));
                        }
                    }
                }
                MakeCandidate {
                    class: class.id,
                    defaults,
                    missing_keyword,
                }
            })
            .collect()
    }

    pub(super) fn lower_slot_read(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        receiver: &ast::Expr,
        slot_name: &str,
        span: Span,
    ) -> Expr {
        let receiver_span = receiver.span();
        let receiver = self.lower_expr(ctx, receiver);
        // `x.f` is `f(x)`: a receiver typing knows to be of a class no
        // class with the slot can be, such as a `<pair>` read with `.head`
        // where a program's class has a `head` slot, calls the built-in.
        if built_in::names_built_in(slot_name)
            && !self.program_defines(slot_name)
            && let Some(class) = self.value_kind_class(self.expr_kind(&receiver))
            && !self.classes.iter().any(|candidate| {
                candidate
                    .direct_slots
                    .iter()
                    .any(|slot| slot.accessor.name == slot_name)
                    && self.classes_may_overlap(candidate.id, class)
            })
        {
            let scope = ctx.scope_start();
            let name = format!("{slot_name} receiver@{}", span.start);
            let bound = self.bind_hidden_local(ctx, id, &name, receiver, receiver_span);
            let arg = ast::Expr::Name {
                id,
                name,
                span: receiver_span,
            };
            let call = self.lower_built_in_call(ctx, id, slot_name, &[arg], &[], None, span);
            ctx.hide_locals_from(scope);
            return with_lets(vec![bound], call, span);
        }
        self.lower_accessor_call(ctx, receiver, slot_name, span)
    }

    /// Whether `x.name` calls `name` rather than reading a slot: no class
    /// has a slot `name`, and `name` is something a call can reach, a
    /// binding, a definition or a built-in such as `head`.
    pub(super) fn calls_for_slot_syntax(&self, ctx: &FunctionContext, name: &str) -> bool {
        !self.has_accessor(name)
            && (ctx.binds(name)
                || CollectionFunction::from_name(name).is_some()
                || self.resolve_function(name).is_some()
                || self.resolve_generic(name).is_some()
                || self.resolve_constant(name).is_some()
                || self.resolve_host_function(name).is_some()
                || built_in::names_built_in(name))
    }

    pub(super) fn lower_slot_assign(
        &mut self,
        ctx: &mut FunctionContext,
        receiver: &ast::Expr,
        slot_name: &str,
        value: &ast::Expr,
        span: Span,
    ) -> Expr {
        let receiver = self.lower_expr(ctx, receiver);
        // A receiver of a class without the slot sends to the setter
        // generic, which dispatches on its class, as a getter's read does.
        let setter_name = slot_setter_name(slot_name);
        if !self.declares_slot(self.expr_kind(&receiver), slot_name)
            && self.slot_getter_named(slot_name).is_some()
            && let Some(setter) = self.resolve_generic(&setter_name).cloned()
        {
            let value = self.lower_expr(ctx, value);
            return self.lower_generic_send(
                ctx,
                &setter,
                vec![value, receiver],
                &setter_name,
                span,
            );
        }
        let receiver = self.narrow_receiver(receiver, slot_name);
        let receiver_kind = self.expr_kind(&receiver);
        // A typed callable slot's signature is expected of the value.
        let signature = match receiver_kind {
            ValueKind::Object(class) => self
                .classes
                .get(class.0 as usize)
                .and_then(|class| {
                    class
                        .effective_slots
                        .iter()
                        .find(|slot| slot.name == slot_name || slot.accessor.name == slot_name)
                })
                .and_then(|slot| slot.callable_signature.clone()),
            _ => None,
        };
        let value = self
            .lower_method_against(ctx, value, signature.as_ref())
            .unwrap_or_else(|| self.lower_expr(ctx, value));
        let ValueKind::Object(class_id) = receiver_kind else {
            // A receiver in error was reported where it went wrong.
            if receiver_kind == ValueKind::Error {
                return Expr::Error { span };
            }
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::SlotReceiverTypeMismatch)
                    .with_arg(DiagnosticArg::text("accessor", slot_name))
                    .with_arg(DiagnosticArg::text("actual", self.kind_name(receiver_kind))),
            );
            return Expr::Error { span };
        };
        let Some(class) = self.classes.get(class_id.0 as usize) else {
            return Expr::Error { span };
        };
        if matches!(class.origin, ClassOrigin::HostBacked { .. }) {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::SlotAssignmentReadOnly)
                    .with_arg(DiagnosticArg::text("class", class.name.clone()))
                    .with_arg(DiagnosticArg::text("slot", slot_name))
                    .with_arg(DiagnosticArg::text("reason", "host-backed")),
            );
            return Expr::Error { span };
        }
        let Some(slot) = class
            .effective_slots
            .iter()
            .find(|slot| slot.name == slot_name || slot.accessor.name == slot_name)
        else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnknownSlot)
                    .with_arg(DiagnosticArg::text("class", class.name.clone()))
                    .with_arg(DiagnosticArg::text("slot", slot_name)),
            );
            return Expr::Error { span };
        };
        if !matches!(slot.origin, SlotOrigin::Native)
            || !matches!(slot.mutability, SlotMutability::Mutable)
        {
            let reason = if matches!(slot.origin, SlotOrigin::HostBacked { .. }) {
                "host-backed"
            } else {
                "constant"
            };
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::SlotAssignmentReadOnly)
                    .with_arg(DiagnosticArg::text("class", class.name.clone()))
                    .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                    .with_arg(DiagnosticArg::text("reason", reason)),
            );
            return Expr::Error { span };
        }
        let value = adapt_literal(value, Some(core::slice::from_ref(&slot.kind)));
        let value = self.narrow(value, slot.kind, slot.callable_signature.as_ref());
        let value_kind = self.expr_kind(&value);
        if !self.kinds_match(slot.kind, value_kind) {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::SlotAssignmentTypeMismatch)
                    .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                    .with_arg(DiagnosticArg::text("expected", self.kind_name(slot.kind)))
                    .with_arg(DiagnosticArg::text("actual", self.kind_name(value_kind))),
            );
        } else if let Some(expected) = &slot.callable_signature {
            ctx.diagnostics.extend(self.callable_value_diagnostic(
                span,
                expected,
                value_kind,
                self.expr_callable_signature(&value).as_ref(),
                |expected, actual| {
                    Diagnostic::error(span, DiagnosticCode::SlotAssignmentTypeMismatch)
                        .with_arg(DiagnosticArg::text("slot", slot.name.clone()))
                        .with_arg(DiagnosticArg::text("expected", expected))
                        .with_arg(DiagnosticArg::text("actual", actual))
                },
            ));
        }
        let setter_name = slot_setter_name(&slot.name);
        let Some(setter) = self.resolve_generic(&setter_name) else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnresolvedGeneric)
                    .with_arg(DiagnosticArg::text("generic", setter_name)),
            );
            return Expr::Error { span };
        };
        // The send checks the new value against a limited slot's range.
        let value = self.limit_value(value, slot.kind, slot.range);
        Expr::GenericCall {
            site: SiteId::PENDING,
            generic: setter.id,
            args: vec![value, receiver],
            span,
        }
    }

    /// Lowers a read of the slot getter `accessor_name` of `receiver`,
    /// `receiver.name` or `name(receiver)`. A receiver of a class with the
    /// slot reads it directly, since a getter is sealed over its slot's
    /// classes; any other receiver sends to the getter generic, which
    /// dispatches on its class (and caches the method it finds). A getter
    /// whose name a definition of the program takes has no generic, so its
    /// receiver must be of a class with the slot, or narrow to the one
    /// class declaring it.
    pub(super) fn lower_accessor_call(
        &mut self,
        ctx: &mut FunctionContext,
        receiver: Expr,
        accessor_name: &str,
        span: Span,
    ) -> Expr {
        if !self.declares_slot(self.expr_kind(&receiver), accessor_name)
            && let Some(generic) = self.slot_getter_named(accessor_name)
            && let Some(symbol) = self.generic_symbols.get(generic.0 as usize).cloned()
        {
            return self.lower_generic_send(ctx, &symbol, vec![receiver], accessor_name, span);
        }
        let receiver = self.narrow_receiver(receiver, accessor_name);
        let Some(class_id) = self.value_kind_class(self.expr_kind(&receiver)) else {
            // A receiver in error was reported where it went wrong.
            if self.expr_kind(&receiver) == ValueKind::Error {
                return Expr::Error { span };
            }
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::SlotReceiverTypeMismatch)
                    .with_arg(DiagnosticArg::text("accessor", accessor_name))
                    .with_arg(DiagnosticArg::text(
                        "actual",
                        self.kind_name(self.expr_kind(&receiver)),
                    )),
            );
            return Expr::Error { span };
        };
        let Some(class) = self.classes.get(class_id.0 as usize) else {
            return Expr::Error { span };
        };
        let Some(slot) = class
            .effective_slots
            .iter()
            .find(|slot| slot.accessor.name == accessor_name)
        else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::UnknownSlot)
                    .with_arg(DiagnosticArg::text("class", class.name.clone()))
                    .with_arg(DiagnosticArg::text("slot", accessor_name)),
            );
            return Expr::Error { span };
        };
        Expr::AccessorCall {
            accessor: slot.accessor.definition,
            receiver: Box::new(receiver),
            class: class_id,
            slot: slot.id,
            result_kind: slot.accessor.result_kind,
            span,
        }
    }
}
