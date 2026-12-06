//! Call lowering, closures, `apply`, keyword arguments, and argument/result checks.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::ast;
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticArgValue, DiagnosticCode};
use crate::identity::{AstNodeId, DefinitionId, DefinitionKind};
use crate::syntax::{self, Span};
use interloko_model::types::IntRange;

use super::*;

/// The keyword names of `signature`, in declaration order.
pub(super) fn keyword_names(signature: &KeywordSignature) -> Vec<String> {
    signature
        .keywords
        .iter()
        .map(|slot| slot.name.clone())
        .collect()
}

/// `signature`, whose last `names.len()` parameters are keyword
/// parameters named `names`, with those moved to its keywords.
pub(super) fn split_keywords(
    mut signature: CallableSignature,
    names: Vec<String>,
) -> CallableSignature {
    let required = signature.params.len().saturating_sub(names.len());
    let kinds = signature.params.split_off(required);
    signature.param_sigs.truncate(required);
    signature.param_ranges.truncate(required);
    signature.keywords = names
        .into_iter()
        .zip(kinds)
        .map(|(name, kind)| CallableKeyword { name, kind })
        .collect();
    signature
}

/// `call` after the hidden `let`s a keyword call evaluates its arguments
/// into, when it needs any.
pub(super) fn with_lets(lets: Vec<Let>, call: Expr, span: Span) -> Expr {
    if lets.is_empty() {
        return call;
    }
    Expr::Block {
        exit: None,
        body: Box::new(Block {
            statements: lets.into_iter().map(Statement::Let).collect(),
            result: call,
            span,
        }),
        cleanup: None,
        span,
    }
}

/// Rewrites each argument type mismatch in `diagnostics`, reported for a
/// call of a callee taking `signature`'s keywords, that is about a keyword
/// argument to name the keyword, rather than its parameter's position.
pub(super) fn name_keyword_mismatches(
    diagnostics: &mut [Diagnostic],
    signature: &KeywordSignature,
) {
    for diagnostic in diagnostics {
        if !matches!(
            diagnostic.code,
            DiagnosticCode::FunctionArgumentTypeMismatch
                | DiagnosticCode::GenericArgumentTypeMismatch
        ) {
            continue;
        }
        let Some(position) = diagnostic.args.iter().find_map(|arg| match arg.value {
            DiagnosticArgValue::Unsigned(index) if arg.name == "argument_index" => {
                usize::try_from(index)
                    .ok()?
                    .checked_sub(1 + signature.required)
            }
            _ => None,
        }) else {
            continue;
        };
        let Some(slot) = signature.keywords.get(position) else {
            continue;
        };
        diagnostic.code = DiagnosticCode::KeywordArgumentTypeMismatch;
        for arg in &mut diagnostic.args {
            match arg.name.as_str() {
                "argument_index" => *arg = DiagnosticArg::text("keyword", slot.name.clone()),
                "function" | "generic" => arg.name = "callee".into(),
                _ => {}
            }
        }
    }
}

/// The hidden locals `apply` evaluates into: its function, the vector of
/// its arguments, its sequence, and each element as it is collected. A
/// space cannot appear in a source name.
pub(super) const APPLY_FUNCTION: &str = "apply function";

pub(super) const APPLY_ARGUMENTS: &str = "apply arguments";

pub(super) const APPLY_SEQUENCE: &str = "apply sequence";

pub(super) const APPLY_ELEMENT: &str = "apply element";

/// How diagnostics name the callee of a call of an operand's value, such
/// as `f(1)(2)`, which has no name of its own.
pub(super) const VALUE_CALLEE: &str = "called value";

impl Lowering {
    /// Lowers `expr` where a callable of `signature` is expected, when it is
    /// an anonymous method: the method takes the types it leaves unwritten
    /// from the signature ([`ExpectedSignature`]). `None` for any other
    /// expression, or without a signature; the caller lowers it as usual.
    pub(super) fn lower_method_against(
        &mut self,
        ctx: &mut FunctionContext,
        expr: &ast::Expr,
        signature: Option<&CallableSignature>,
    ) -> Option<Expr> {
        let signature = signature?;
        let ast::Expr::Function {
            params,
            rest,
            return_type,
            body,
            span,
            ..
        } = expr
        else {
            return None;
        };
        Some(self.lower_closure_expr(
            ctx,
            params,
            rest.as_deref(),
            return_type.as_ref(),
            body,
            *span,
            Some(signature),
        ))
    }

    /// Lowers call arguments, each where its parameter's callable signature
    /// in `signatures`, if any, is expected ([`Self::lower_method_against`]).
    pub(super) fn lower_args_against(
        &mut self,
        ctx: &mut FunctionContext,
        args: &[ast::Expr],
        signatures: &[Option<CallableSignature>],
    ) -> Vec<Expr> {
        args.iter()
            .enumerate()
            .map(|(index, arg)| {
                let signature = signatures.get(index).and_then(Option::as_ref);
                self.lower_method_against(ctx, arg, signature)
                    .unwrap_or_else(|| self.lower_expr(ctx, arg))
            })
            .collect()
    }

    /// Lowers a call of the name `callee`. As in Dylan, the innermost
    /// binding of the name wins: a local or captured binding, then a
    /// definition of the program (a function, host function, constant,
    /// generic of its own or slot getter), and only then the kernel's
    /// built-in of that name. Code the compiler writes calls the kernel by
    /// names that start with `%`, which no source name can.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_named_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        if let Some(target) = self.local_callable_target(ctx, callee, span) {
            // A binding that names a function or generic statically calls
            // it as a call of its name does.
            if let ValueKind::KnownCallable(callable) = self.expr_kind(&target)
                && let Some(call) =
                    self.lower_known_binding_call(ctx, id, callable, args, keywords, span)
            {
                return call;
            }
            let signatures = self
                .callable_signature_of(&target)
                .map(|signature| signature.param_sigs)
                .unwrap_or_default();
            let lowered_args = self.lower_args_against(ctx, args, &signatures);
            return self.lower_value_call(
                ctx,
                id,
                Some(callee),
                target,
                lowered_args,
                keywords,
                expected_results,
                span,
            );
        }
        if !self.program_defines(callee)
            && built_in::names_built_in(callee)
            && self.has_accessor(callee)
        {
            return self.lower_getter_or_built_in_call(
                ctx,
                id,
                callee,
                args,
                keywords,
                expected_results,
                span,
            );
        }
        if self.program_defines(callee) {
            return self.lower_definition_call(
                ctx,
                id,
                callee,
                args,
                keywords,
                expected_results,
                span,
            );
        }
        self.lower_built_in_call(ctx, id, callee, args, keywords, expected_results, span)
    }

    /// Whether a binding or definition of the program takes `name` from
    /// the kernel's built-in of that name; see [`Self::lower_named_call`].
    pub(super) fn binding_or_definition(&self, ctx: &FunctionContext, name: &str) -> bool {
        ctx.binds_lexically(name) || self.program_defines(name)
    }

    /// Whether a definition of the program takes `name` from the kernel's
    /// built-in of that name: a function, host function, constant, generic
    /// of its own or slot getter. A method of a kernel collection generic
    /// joins it rather than replacing it, and so does a slot getter of the
    /// same name, which serves its own class.
    pub(super) fn program_defines(&self, name: &str) -> bool {
        if self.kernel_scope {
            return false;
        }
        self.shadows_collection_generic(name)
            || self.resolve_constant(name).is_some()
            || (CollectionFunction::from_name(name).is_none()
                && !built_in::names_built_in(name)
                && self.has_accessor(name))
    }

    /// Lowers a call of `callee`, a built-in's name that a slot's getter
    /// has too and no other definition of the program takes. The getter
    /// serves a call of one receiver of a class with the slot, read
    /// directly; every other call is the built-in's, so a class with a
    /// slot `apply` or `make` leaves `apply(f, x)` and `make(<c>)` alone.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_getter_or_built_in_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let ([receiver], []) = (args, keywords) else {
            return self.lower_built_in_call(
                ctx,
                id,
                callee,
                args,
                keywords,
                expected_results,
                span,
            );
        };
        let value = self.lower_expr(ctx, receiver);
        if self.declares_slot(self.expr_kind(&value), callee) {
            return self.lower_accessor_call(ctx, value, callee, span);
        }
        // The built-in reads the receiver, evaluated once, from a local
        // whose name source cannot spell.
        let scope = ctx.scope_start();
        let name = format!("{callee} argument@{}", span.start);
        let bound = self.bind_hidden_local(ctx, id, &name, value, receiver.span());
        let arg = ast::Expr::Name {
            id,
            name,
            span: receiver.span(),
        };
        let call =
            self.lower_built_in_call(ctx, id, callee, &[arg], keywords, expected_results, span);
        ctx.hide_locals_from(scope);
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(bound)],
                result: call,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Lowers a call of `callee`, a definition of the program.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_definition_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        if let Some(signature) = self.keyword_signature(callee).cloned() {
            return self.lower_keyword_call(ctx, id, callee, &signature, args, keywords, span);
        }
        // A constant holds a value, which the call calls as any operand's.
        if let Some(constant) = self.resolve_constant(callee).cloned()
            && self.resolve_function(callee).is_none()
            && self.resolve_host_function(callee).is_none()
            && self.resolve_generic(callee).is_none()
        {
            let target = Expr::ConstantRef {
                constant: constant.id,
                result_kind: constant.kind,
                callable_signature: constant.callable_signature,
                span,
            };
            let signatures = self
                .callable_signature_of(&target)
                .map(|signature| signature.param_sigs)
                .unwrap_or_default();
            let lowered_args = self.lower_args_against(ctx, args, &signatures);
            return self.lower_value_call(
                ctx,
                id,
                None,
                target,
                lowered_args,
                keywords,
                expected_results,
                span,
            );
        }
        for keyword in keywords {
            ctx.diagnostics
                .push(Self::unexpected_keyword(callee, keyword));
        }
        // An anonymous method passed where a function takes a typed callable
        // takes its types from that signature.
        let signatures = self
            .resolve_function(callee)
            .map(|symbol| symbol.param_callable_sigs.clone())
            .unwrap_or_default();
        let mut lowered_args = self.lower_args_against(ctx, args, &signatures);
        if let Some(symbol) = self.resolve_function(callee).cloned() {
            return self.lower_function_call(ctx, &symbol, lowered_args, callee, span);
        }
        if let Some(function) = self.resolve_host_function(callee).cloned() {
            if function.param_kinds.len() == args.len() {
                adapt_literal_args(&mut lowered_args, function.param_kinds.iter().map(Some));
                self.narrow_args(&mut lowered_args, &function.param_kinds, &[]);
                for (index, (arg, expected)) in
                    lowered_args.iter().zip(&function.param_kinds).enumerate()
                {
                    let actual = self.expr_kind(arg);
                    if !self.kinds_match(*expected, actual) {
                        ctx.diagnostics.push(
                            Diagnostic::error(
                                arg.span(),
                                DiagnosticCode::FunctionArgumentTypeMismatch,
                            )
                            .with_arg(DiagnosticArg::text("function", callee))
                            .with_arg(DiagnosticArg::unsigned(
                                "argument_index",
                                u64::try_from(index + 1).unwrap_or(u64::MAX),
                            ))
                            .with_arg(DiagnosticArg::text("expected", self.kind_name(*expected)))
                            .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                        );
                    }
                }
                return Expr::HostCall {
                    function: function.id,
                    args: lowered_args,
                    result_kind: function.result_kind,
                    span,
                };
            }
            ctx.diagnostics.push(Self::arity_mismatch(
                callee,
                function.param_kinds.len(),
                args.len(),
                span,
            ));
            return Expr::Error { span };
        }
        // A slot's getter reads a receiver of the slot's class directly.
        if self.slot_getter_named(callee).is_some() && lowered_args.len() == 1 {
            let receiver = lowered_args.into_iter().next().expect("one argument");
            return self.lower_accessor_call(ctx, receiver, callee, span);
        }
        if let Some(symbol) = self.resolve_generic(callee).cloned() {
            return self.lower_generic_send(ctx, &symbol, lowered_args, callee, span);
        }
        // A slot getter whose name a definition of the program takes too,
        // the one definition left.
        if lowered_args.len() != 1 {
            ctx.diagnostics
                .push(Self::arity_mismatch(callee, 1, args.len(), span));
            return Expr::Error { span };
        }
        let receiver = lowered_args.into_iter().next().expect("arity was checked");
        self.lower_accessor_call(ctx, receiver, callee, span)
    }

    /// Resolves a call's callee to a lexical `<callable>` local or capture.
    ///
    /// Lexical bindings shadow module definitions, so `exit(42)` calls a
    /// block's exit procedure and `f(x)` calls a local closure. Locals of any
    /// other kind leave the name to module resolution.
    /// The local or captured binding named `name`, read, when there is
    /// one: a call of `name` calls its value.
    pub(super) fn local_callable_target(
        &self,
        ctx: &mut FunctionContext,
        name: &str,
        span: Span,
    ) -> Option<Expr> {
        if let Some(local) = ctx.find_local(name) {
            return Some(Expr::Local {
                local,
                result_kind: ctx.local_kind(local),
                callable_signature: ctx.local_callable_signature(local),
                span,
            });
        }
        if !ctx.binds_lexically(name) {
            return None;
        }
        let capture = ctx.find_capture_or_add(name)?;
        Some(Expr::Capture {
            capture,
            result_kind: ctx.capture_kind(capture),
            callable_signature: ctx.capture_callable_signature(capture),
            span,
        })
    }

    pub(super) fn lower_known_name(
        &mut self,
        ctx: &mut FunctionContext,
        name: &str,
        span: Span,
    ) -> Expr {
        if let Some(symbol) = self.resolve_constant(name) {
            return Expr::ConstantRef {
                constant: symbol.id,
                result_kind: symbol.kind,
                callable_signature: symbol.callable_signature.clone(),
                span,
            };
        }
        if let Some(symbol) = self.resolve_function(name) {
            return Expr::KnownCallable {
                callable: KnownCallable::DirectFunction(symbol.id),
                span,
            };
        }
        if let Some(symbol) = self.resolve_generic(name) {
            return Expr::KnownCallable {
                callable: KnownCallable::GenericFunction(symbol.id),
                span,
            };
        }
        // A slot's getter is a generic, made the first time a value names
        // it.
        if let Some(generic) = self.slot_getter_named(name) {
            return Expr::KnownCallable {
                callable: KnownCallable::GenericFunction(generic),
                span,
            };
        }
        // `\+` names the built-in generic the operator sends to.
        if let Some(operator) = operator_generic(name) {
            return Expr::KnownCallable {
                callable: KnownCallable::GenericFunction(self.numeric_generic(operator)),
                span,
            };
        }
        if let Some(callable) = self.built_in_value(name) {
            return Expr::KnownCallable { callable, span };
        }
        let diagnostic = match self.spaced_hyphen_suggestion(ctx, name) {
            _ if built_in::FORMS.contains(&name) => {
                Diagnostic::error(span, DiagnosticCode::BuiltInFormValue)
                    .with_arg(DiagnosticArg::text("function", name))
            }
            Some(spaced) => Diagnostic::error(span, DiagnosticCode::UnresolvedHyphenatedLocal)
                .with_arg(DiagnosticArg::text("local", name))
                .with_arg(DiagnosticArg::text("spaced", spaced)),
            None => Diagnostic::error(span, DiagnosticCode::UnresolvedLocal)
                .with_arg(DiagnosticArg::text("local", name)),
        };
        ctx.diagnostics.push(diagnostic);
        Expr::Error { span }
    }

    /// Suggests the spaced form of an unresolved hyphenated name.
    ///
    /// A hyphen is a name character, so `x-1` is one name rather than a
    /// subtraction. When the name splits at a hyphen into a value that is in
    /// scope and either a number or another value in scope, the author most
    /// likely meant to subtract: `x-1` suggests `x - 1` and `a-b` suggests
    /// `a - b`. The first such split wins.
    pub(super) fn spaced_hyphen_suggestion(
        &self,
        ctx: &FunctionContext,
        name: &str,
    ) -> Option<String> {
        let is_value = |text: &str| syntax::is_name(text) && self.names_value(ctx, text);
        name.match_indices('-').find_map(|(index, _)| {
            let (left, right) = (&name[..index], &name[index + 1..]);
            (is_value(left) && (syntax::is_number(right) || is_value(right)))
                .then(|| format!("{left} - {right}"))
        })
    }

    /// Whether `name` resolves as a value at this point, without recording
    /// a closure capture the way resolving it for real would.
    pub(super) fn names_value(&self, ctx: &FunctionContext, name: &str) -> bool {
        ctx.binds(name)
            || self.resolve_constant(name).is_some()
            || self.resolve_function(name).is_some()
            || self.resolve_generic(name).is_some()
            || self.has_accessor(name)
    }

    /// Lowers `local method …, method …;`, binding each method to its name
    /// for the rest of the body: one `let` of the group's closures.
    ///
    /// Every name is bound before any method is lowered, so each may call
    /// itself and the others. A method that writes its result types is
    /// called through its signature there; one that writes none, through
    /// an untyped `<function>`, since its results are known only once its
    /// body is. Calls after the group see each method's own signature. When
    /// a method calls one of the group, the bindings live in shared cells
    /// that exist before the closures capturing them are made: a `let`
    /// whose closures capture the locals it binds is the IR's `letrec`,
    /// which lowering makes the cells for first.
    pub(super) fn lower_local_methods(
        &mut self,
        ctx: &mut FunctionContext,
        methods: &[ast::LocalMethod],
    ) -> Statement {
        let recursive = ast::local_methods_recursive(methods);
        let mut locals = Vec::with_capacity(methods.len());
        for method in methods {
            if ctx.find_local(&method.name).is_some() {
                ctx.diagnostics.push(
                    Diagnostic::error(method.span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("local", method.name.clone())),
                );
            }
            let signature = self.declared_method_signature(&method.function);
            let local = ctx.add_local(
                self.local_definition(method.definition, &method.name),
                method.name.clone(),
                ValueKind::Callable,
                signature,
                method.span,
            );
            if recursive && let Some(local) = ctx.locals.get_mut(local.0 as usize) {
                local.shared = true;
            }
            locals.push(local);
        }
        let values = methods
            .iter()
            .map(|method| self.lower_expr(ctx, &method.function))
            .collect::<Vec<_>>();
        // Calls after the group, and only those, call each method as it is.
        for (value, local) in values.iter().zip(&locals) {
            let signature = self.expr_callable_signature(value);
            if let Some(binding) = ctx.locals.get_mut(local.0 as usize) {
                binding.callable_signature = signature;
            }
        }
        let span = methods
            .iter()
            .map(|method| method.function.span())
            .reduce(Span::cover)
            .unwrap_or_default();
        let value = match <[Expr; 1]>::try_from(values) {
            Ok([value]) => value,
            Err(values) => Expr::Values {
                result_kinds: vec![ValueKind::Callable; values.len()],
                values,
                span,
            },
        };
        Statement::Let(Let {
            local: locals[0],
            locals,
            value,
            span,
        })
    }

    /// The signature a local method declares, before its body is lowered:
    /// its parameters' written types or `<object>`, a `#rest` parameter's
    /// `<vector>`, and its written results. `None` when it writes no
    /// results, which only its body gives.
    pub(super) fn declared_method_signature(
        &mut self,
        function: &ast::Expr,
    ) -> Option<CallableSignature> {
        let ast::Expr::Function {
            params,
            rest,
            return_type,
            ..
        } = function
        else {
            return None;
        };
        // Lowering the method reports what its types get wrong.
        let reported = self.diagnostics.len();
        let results = self.resolve_result_annotation_detail(return_type.as_ref()?);
        let mut resolved = params
            .iter()
            .map(|param| {
                self.resolve_function_type_detail(param.type_annotation.as_ref(), ValueKind::Any)
            })
            .collect::<Vec<_>>();
        self.diagnostics.truncate(reported);
        if rest.is_some() {
            resolved.push(self.rest_param_type());
        }
        Some(CallableSignature {
            params: resolved.iter().map(|param| param.kind).collect(),
            param_sigs: resolved
                .iter()
                .map(|param| param.callable_signature.clone())
                .collect(),
            param_ranges: resolved.iter().map(|param| param.range).collect(),
            results: results.kinds,
            result_sigs: results.callable_sigs,
            result_ranges: results.ranges,
            keywords: Vec::new(),
            rest: rest.is_some(),
        })
    }

    /// The type of a `#rest` parameter: a `<vector>` of the arguments
    /// after the required ones, which the call makes.
    pub(super) fn rest_param_type(&self) -> ResolvedType {
        ResolvedType {
            kind: ValueKind::Vector(
                self.builtin_value_class(BuiltinValueClass::Vector)
                    .unwrap_or(ClassId(u32::MAX)),
            ),
            callable_signature: None,
            range: None,
        }
    }

    /// Lowers the anonymous method `method (params) => return_type body
    /// end`, taking what it leaves unwritten from the `expected` signature
    /// of the position it is written in; see [`ExpectedSignature`].
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_closure_expr(
        &mut self,
        ctx: &mut FunctionContext,
        params: &[ast::FunctionParam],
        rest: Option<&ast::FunctionParam>,
        return_type: Option<&ast::ResultAnnotation>,
        body: &ast::Block,
        span: Span,
        expected: Option<&CallableSignature>,
    ) -> Expr {
        let id = ClosureId(u32::try_from(self.closures.len()).unwrap_or(u32::MAX));
        self.closures.push(Closure {
            id,
            params: Vec::new(),
            param_kinds: Vec::new(),
            param_callable_sigs: Vec::new(),
            param_ranges: Vec::new(),
            captures: Vec::new(),
            locals: Vec::new(),
            body: Block {
                statements: Vec::new(),
                result: Expr::Error { span },
                span,
            },
            result_kinds: vec![ValueKind::Error],
            result_callable_sigs: vec![None],
            result_ranges: vec![None],
            return_annotation: None,
            entry_checks: Vec::new(),
            rest: false,
            restart_guard: false,
            expected: None,
            span,
        });

        // A signature of the method's arity without keywords lends its
        // types to what the method leaves unwritten; a method taking
        // `#rest` takes none.
        let expected = expected.filter(|signature| {
            signature.params.len() == params.len()
                && signature.keywords.is_empty()
                && !signature.rest
                && rest.is_none()
        });
        let mut closure_ctx =
            FunctionContext::for_closure(ctx.visible_local_sources(), ctx.exit_definitions.clone());
        closure_ctx.shared_names.clone_from(&ctx.shared_names);
        closure_ctx.loop_variables.clone_from(&ctx.loop_variables);
        let mut param_ids = Vec::new();
        let mut param_kinds = Vec::new();
        let mut param_callable_sigs = Vec::new();
        let mut param_ranges = Vec::new();
        for (index, param) in params.iter().enumerate() {
            if closure_ctx.find_local(&param.name).is_some() {
                closure_ctx.diagnostics.push(
                    Diagnostic::error(param.span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("local", param.name.clone())),
                );
            }
            // An unwritten type is the expected parameter's, or `<object>`.
            let resolved = match (param.type_annotation.as_ref(), expected) {
                (None, Some(expected)) => ResolvedType {
                    kind: expected.params[index],
                    callable_signature: expected.param_sig(index).cloned(),
                    range: expected.param_range(index),
                },
                (annotation, _) => self.resolve_function_type_detail(annotation, ValueKind::Any),
            };
            param_kinds.push(resolved.kind);
            param_callable_sigs.push(resolved.callable_signature.clone());
            param_ranges.push(resolved.range);
            let local = closure_ctx.add_local(
                DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Local,
                    &param.name,
                    &format!("closure:{}:param", id.0),
                ),
                param.name.clone(),
                resolved.kind,
                resolved.callable_signature,
                param.span,
            );
            closure_ctx.limit_local(local, resolved.range);
            closure_ctx.allow_assignment(local);
            param_ids.push(local);
        }
        // A `#rest` parameter is the last, a `<vector>` the call makes.
        if let Some(rest) = rest {
            if closure_ctx.find_local(&rest.name).is_some() {
                closure_ctx.diagnostics.push(
                    Diagnostic::error(rest.span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("local", rest.name.clone())),
                );
            }
            let kind = self.rest_param_type().kind;
            param_kinds.push(kind);
            param_callable_sigs.push(None);
            param_ranges.push(None);
            let local = closure_ctx.add_local(
                DefinitionId::new(
                    self.source_file,
                    DefinitionKind::Local,
                    &rest.name,
                    &format!("closure:{}:param", id.0),
                ),
                rest.name.clone(),
                kind,
                None,
                rest.span,
            );
            closure_ctx.allow_assignment(local);
            param_ids.push(local);
        }

        let (return_annotation, annotated_return_callable_sigs, annotated_ranges) =
            match (return_type, expected) {
                (Some(annotation), _) => {
                    let resolved = self.resolve_result_annotation_detail(annotation);
                    (
                        Some(resolved.kinds),
                        resolved.callable_sigs,
                        resolved.ranges,
                    )
                }
                // Unwritten results are the expected ones.
                (None, Some(expected)) => (
                    Some(expected.results.clone()),
                    expected.result_sigs.clone(),
                    expected.result_ranges.clone(),
                ),
                (None, None) => (None, Vec::new(), Vec::new()),
            };
        let mut lowered_body = self.lower_result_block(
            &mut closure_ctx,
            body,
            return_annotation.as_deref(),
            &annotated_return_callable_sigs,
        );
        if return_annotation.as_deref() == Some(&[]) {
            discard_results(&mut lowered_body);
        } else if let Some(expected) = return_annotation.as_deref() {
            let result = core::mem::replace(
                &mut lowered_body.result,
                Expr::Error {
                    span: lowered_body.span,
                },
            );
            lowered_body.result = self.narrow_results(
                &mut closure_ctx,
                result,
                expected,
                &annotated_return_callable_sigs,
                "closure-result",
            );
        }
        let body_kinds = self.expr_kinds(&lowered_body.result);
        let body_callable_sigs = self.expr_result_callable_signatures(&lowered_body.result);
        let result_kinds = return_annotation
            .clone()
            .unwrap_or_else(|| body_kinds.clone());
        let result_callable_sigs = if return_annotation.is_some() {
            annotated_return_callable_sigs
        } else {
            body_callable_sigs.clone()
        };
        if let Some(expected) = &return_annotation {
            let mismatch = |expected: String, actual: String| {
                Diagnostic::error(
                    body.result.span(),
                    DiagnosticCode::FunctionReturnTypeMismatch,
                )
                .with_arg(DiagnosticArg::text("function", "<closure>"))
                .with_arg(DiagnosticArg::text("expected", expected))
                .with_arg(DiagnosticArg::text("actual", actual))
            };
            if self.result_kinds_match(expected, &body_kinds) {
                closure_ctx
                    .diagnostics
                    .extend(self.callable_results_diagnostics(
                        body.result.span(),
                        &result_callable_sigs,
                        &body_kinds,
                        &body_callable_sigs,
                        mismatch,
                    ));
            } else {
                closure_ctx.diagnostics.push(mismatch(
                    self.result_kinds_name(expected),
                    self.result_kinds_name(&body_kinds),
                ));
            }
        }

        let result_ranges = if return_annotation.is_some() {
            annotated_ranges
        } else {
            vec![None; result_kinds.len()]
        };
        let result_kinds = self.check_result_ranges(
            &mut closure_ctx,
            &mut lowered_body,
            &result_kinds,
            &result_callable_sigs,
            &result_ranges,
        );
        let captures = closure_ctx.captures.clone();
        self.diagnostics.extend(closure_ctx.diagnostics);
        // An assignment through a capture assigns the enclosing local.
        for local in &closure_ctx.assigned_captures {
            ctx.note_assignment(*local);
        }
        if let Some(slot) = self.closures.get_mut(id.0 as usize) {
            *slot = Closure {
                id,
                params: param_ids,
                param_kinds: param_kinds.clone(),
                param_callable_sigs: param_callable_sigs.clone(),
                param_ranges: param_ranges.clone(),
                captures: captures.clone(),
                locals: closure_ctx.locals,
                body: lowered_body,
                result_kinds: result_kinds.clone(),
                result_callable_sigs: result_callable_sigs.clone(),
                result_ranges: result_ranges.clone(),
                return_annotation,
                entry_checks: Vec::new(),
                rest: rest.is_some(),
                restart_guard: false,
                expected: expected
                    .map(|signature| ExpectedSignature {
                        signature: signature.clone(),
                        params: params
                            .iter()
                            .map(|param| param.type_annotation.is_none())
                            .collect(),
                        results: return_type.is_none(),
                    })
                    .filter(ExpectedSignature::takes_anything),
                span,
            };
        }

        let callable_signature = CallableSignature {
            params: param_kinds,
            param_sigs: param_callable_sigs,
            param_ranges,
            results: result_kinds,
            result_sigs: result_callable_sigs,
            result_ranges,
            keywords: Vec::new(),
            rest: rest.is_some(),
        };
        Expr::Closure {
            closure: id,
            captures,
            result_kind: ValueKind::Callable,
            callable_signature,
            span,
        }
    }

    /// Lowers Dylan's `apply(f, a, …, sequence)`: a call of `f` with `a,
    /// …` and then each element of `sequence`, which it spreads. `f` is
    /// evaluated first, then the arguments in order. The arguments travel
    /// in one `<vector>`, `sequence` itself when nothing precedes it and it
    /// is one, and lowering calls the value with its elements
    /// ([`CallArguments::Spread`]), checked by its entry as any boxed
    /// call's are. `apply` passes no keywords.
    pub(super) fn lower_apply(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        args: &[ast::Expr],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let [target, rest @ ..] = args else {
            ctx.diagnostics
                .push(Diagnostic::error(span, DiagnosticCode::ApplyArityMismatch));
            return Expr::Error { span };
        };
        let Some((sequence, prefix)) = rest.split_last() else {
            ctx.diagnostics
                .push(Diagnostic::error(span, DiagnosticCode::ApplyArityMismatch));
            return Expr::Error { span };
        };
        let scope = ctx.scope_start();
        let mut statements = Vec::new();
        let target = self.lower_expr(ctx, target);
        let target = match self.expr_kind(&target) {
            ValueKind::Callable
            | ValueKind::KnownCallable(_)
            | ValueKind::GenericFunctionObject(_)
            | ValueKind::Error => target,
            ValueKind::Any => self.narrow(target, ValueKind::Callable, None),
            actual => {
                ctx.diagnostics.push(
                    Diagnostic::error(target.span(), DiagnosticCode::ApplyTargetTypeMismatch)
                        .with_arg(DiagnosticArg::text("expected", "<callable>"))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                );
                Expr::Error { span }
            }
        };
        // The function is evaluated before the arguments, which may assign
        // a local holding it; only a binding of a definition always holds
        // the same one.
        let target = match target {
            Expr::KnownCallable { .. } | Expr::Error { .. } => target,
            target if matches!(self.expr_kind(&target), ValueKind::KnownCallable(_)) => target,
            target => {
                let name = format!("{APPLY_FUNCTION}@{}", span.start);
                let bound = self.bind_hidden_local(ctx, id, &name, target, span);
                let read = Expr::Local {
                    local: bound.local,
                    result_kind: ctx.local_kind(bound.local),
                    callable_signature: ctx.local_callable_signature(bound.local),
                    span,
                };
                statements.push(Statement::Let(bound));
                read
            }
        };
        let prefix = prefix
            .iter()
            .map(|arg| self.lower_expr(ctx, arg))
            .collect::<Vec<_>>();
        let sequence_span = sequence.span();
        let sequence = self.lower_expr(ctx, sequence);
        let arguments =
            if prefix.is_empty() && matches!(self.expr_kind(&sequence), ValueKind::Vector(_)) {
                sequence
            } else {
                self.apply_arguments(
                    ctx,
                    id,
                    prefix,
                    sequence,
                    sequence_span,
                    &mut statements,
                    span,
                )
            };
        if self.expr_kind(&target) == ValueKind::Error
            || self.expr_kind(&arguments) == ValueKind::Error
        {
            ctx.hide_locals_from(scope);
            return Expr::Error { span };
        }
        let arguments_kind = self.expr_kind(&arguments);
        let signature = match self.expr_kind(&target) {
            ValueKind::GenericFunctionObject(generic) => {
                self.known_callable_signature(KnownCallable::GenericFunction(generic))
            }
            _ => self.callable_signature_of(&target),
        };
        let call = match signature {
            // A block's exit procedure never returns, so nothing relies on
            // its results.
            Some(signature) if ctx.is_block_exit(&target) => {
                let result_len = signature.results.len();
                Expr::CallableCall {
                    callable: Box::new(target),
                    args: vec![arguments],
                    arguments: CallArguments::Spread,
                    arg_kinds: vec![arguments_kind],
                    keywords: Vec::new(),
                    result_kinds: signature.results,
                    result_callable_sigs: vec![None; result_len],
                    span,
                }
            }
            Some(signature) => {
                let called = CallableSignature {
                    results: signature.results,
                    result_sigs: signature.result_sigs,
                    result_ranges: signature.result_ranges,
                    ..CallableSignature::flat(vec![arguments_kind], Vec::new())
                };
                self.checked_callable_call(
                    ctx,
                    target,
                    vec![arguments],
                    CallArguments::Spread,
                    called,
                    Self::signature_result_check,
                    span,
                )
                .unwrap_or_else(|diagnostic| {
                    ctx.diagnostics.push(diagnostic);
                    Expr::Error { span }
                })
            }
            // As for any untyped call, one `<object>` where nothing
            // narrower is expected.
            None => self
                .checked_callable_call(
                    ctx,
                    target,
                    vec![arguments],
                    CallArguments::Spread,
                    CallableSignature::flat(
                        vec![arguments_kind],
                        expected_results.unwrap_or(&[ValueKind::Any]).to_vec(),
                    ),
                    Self::untyped_result_check,
                    span,
                )
                .unwrap_or_else(|diagnostic| {
                    ctx.diagnostics.push(diagnostic);
                    Expr::Error { span }
                }),
        };
        ctx.hide_locals_from(scope);
        if statements.is_empty() {
            return call;
        }
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements,
                result: call,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// The `<vector>` of `apply`'s arguments, `prefix` and then each
    /// element of `sequence`, which is checked to be a `<sequence>`: a
    /// `<stretchy-vector>` the statements pushed to `statements` fill, in
    /// order. A `for` collects the elements, so any sequence the iteration
    /// protocol covers spreads.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_arguments(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        prefix: Vec<Expr>,
        sequence: Expr,
        sequence_span: Span,
        statements: &mut Vec<Statement>,
        span: Span,
    ) -> Expr {
        let collected = format!("{APPLY_ARGUMENTS}@{}", span.start);
        let make = Expr::IntrinsicCall {
            intrinsic: Intrinsic::MakeStretchyVector,
            args: vec![
                Expr::ConstI64 { value: 0, span },
                Expr::ConstBool { value: false, span },
            ],
            result_kind: self.intrinsic_result_kind(Intrinsic::MakeStretchyVector),
            span,
        };
        let bound = self.bind_hidden_local(ctx, id, &collected, make, span);
        let read = Expr::Local {
            local: bound.local,
            result_kind: ctx.local_kind(bound.local),
            callable_signature: None,
            span,
        };
        statements.push(Statement::Let(bound));
        for arg in prefix {
            let arg_span = arg.span();
            statements.push(Statement::Expr(Expr::IntrinsicCall {
                intrinsic: Intrinsic::StretchyAdd,
                args: vec![read.clone(), arg],
                result_kind: self.intrinsic_result_kind(Intrinsic::StretchyAdd),
                span: arg_span,
            }));
        }
        let actual = self.expr_kind(&sequence);
        let expected = self
            .resolve_class("<sequence>")
            .map_or(ValueKind::Error, |class| ValueKind::Object(class.id));
        let sequence = self.narrow(sequence, expected, None);
        if actual != ValueKind::Error && !self.kinds_match(expected, self.expr_kind(&sequence)) {
            ctx.diagnostics.push(
                Diagnostic::error(sequence_span, DiagnosticCode::ApplySequenceTypeMismatch)
                    .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
            );
            return Expr::Error { span };
        }
        let elements = format!("{APPLY_SEQUENCE}@{}", span.start);
        statements.push(Statement::Let(self.bind_hidden_local(
            ctx,
            id,
            &elements,
            sequence,
            sequence_span,
        )));
        let name = |name: &str| ast::Expr::Name {
            id,
            name: name.into(),
            span: sequence_span,
        };
        let element = format!("{APPLY_ELEMENT}@{}", span.start);
        let collect = ast::Expr::For {
            id,
            clauses: vec![ast::ForClause::Collection(ast::CollectionFor {
                binding: ast::LetBinding {
                    definition: DefinitionId::new(
                        self.source_file,
                        DefinitionKind::Local,
                        &element,
                        &id.raw().to_string(),
                    ),
                    name: element.clone(),
                    type_annotation: None,
                    span: sequence_span,
                },
                collection: Box::new(name(&elements)),
                span: sequence_span,
            })],
            body: Box::new(ast::Block {
                id,
                statements: Vec::new(),
                result: ast::Expr::Call {
                    id,
                    callee: CollectionFunction::Add.kernel_name().into(),
                    args: vec![name(&collected), name(&element)],
                    keywords: Vec::new(),
                    span: sequence_span,
                },
                span: sequence_span,
            }),
            span: sequence_span,
        };
        statements.push(Statement::Expr(self.lower_expr_expected_results(
            ctx,
            &collect,
            Some(&[]),
        )));
        read
    }

    /// The index of the first keyword parameter of the generic `name` of
    /// `arity` parameters: `arity` when it takes no keywords.
    pub(super) fn keyword_start(&self, name: &str, arity: usize) -> usize {
        if let Some(function) = CollectionFunction::from_name(name)
            && self
                .collection_generics
                .iter()
                .any(|(existing, _)| *existing == function)
            && !self.shadows_collection_generic(name)
        {
            return function.arity();
        }
        self.keyword_generics
            .iter()
            .find(|(owner, _)| owner == name)
            .map_or(arity, |(_, signature)| signature.required)
    }

    /// The keyword names of `generic`, a source or kernel collection
    /// generic, in declaration order.
    pub(super) fn generic_keyword_names(&self, generic: &GenericSymbol) -> Vec<String> {
        if let Some((function, _)) = self
            .collection_generics
            .iter()
            .find(|(_, id)| *id == generic.id)
        {
            return function
                .keywords()
                .iter()
                .map(|name| (*name).into())
                .collect();
        }
        self.keyword_generics
            .iter()
            .find(|(owner, _)| *owner == generic.name)
            .map(|(_, signature)| keyword_names(signature))
            .unwrap_or_default()
    }

    /// The keyword parameters of the function or generic a call of `name`
    /// calls, when it takes any. A built-in collection generic's are
    /// [`keywords::kernel_signature`].
    pub(super) fn keyword_signature(&self, name: &str) -> Option<&KeywordSignature> {
        let table = if self.resolve_function(name).is_some() {
            &self.keyword_functions
        } else if self.resolve_generic(name).is_some() {
            &self.keyword_generics
        } else {
            return None;
        };
        table
            .iter()
            .find(|(owner, _)| owner == name)
            .map(|(_, signature)| signature)
    }

    /// `$unsupplied`: the one kernel object, which a keyword declared
    /// without a default takes when a call does not pass it.
    pub(super) fn unsupplied(&self, span: Span) -> Expr {
        Expr::IntrinsicCall {
            intrinsic: Intrinsic::Unsupplied,
            args: Vec::new(),
            result_kind: ValueKind::Any,
            span,
        }
    }

    /// The marker a call through a callable value passes for a keyword it
    /// does not pass ([`Intrinsic::KeywordAbsent`]).
    pub(super) fn keyword_absent(&self, span: Span) -> Expr {
        Expr::IntrinsicCall {
            intrinsic: Intrinsic::KeywordAbsent,
            args: Vec::new(),
            result_kind: ValueKind::Any,
            span,
        }
    }

    /// Lowers a call of the function or generic `callee`, which takes the
    /// keyword parameters `signature`: a direct call or a send passing
    /// every parameter, keywords in declaration order.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_keyword_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        signature: &KeywordSignature,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Expr {
        let scope = ctx.scope_start();
        // A function's typed callable parameters' signatures are expected
        // of its arguments; a generic's parameters have none.
        let signatures = self
            .resolve_function(callee)
            .map(|symbol| symbol.param_callable_sigs.clone())
            .unwrap_or_default();
        let positional = self.lower_args_against(ctx, args, &signatures);
        let first_diagnostic = ctx.diagnostics.len();
        let call = if let Some(symbol) = self.resolve_function(callee).cloned() {
            let kinds = symbol
                .param_kinds
                .iter()
                .copied()
                .map(Some)
                .collect::<Vec<_>>();
            self.lower_keyword_args(
                ctx,
                id,
                callee,
                signature,
                &kinds,
                &signatures,
                positional,
                keywords,
                span,
            )
            .map(|(lets, args)| {
                (
                    lets,
                    self.lower_function_call(ctx, &symbol, args, callee, span),
                )
            })
        } else if let Some(symbol) = self.resolve_generic(callee).cloned() {
            self.lower_keyword_args(
                ctx,
                id,
                callee,
                signature,
                &symbol.param_kinds,
                &[],
                positional,
                keywords,
                span,
            )
            .map(|(lets, args)| {
                (
                    lets,
                    self.lower_generic_send(ctx, &symbol, args, callee, span),
                )
            })
        } else {
            None
        };
        ctx.hide_locals_from(scope);
        name_keyword_mismatches(&mut ctx.diagnostics[first_diagnostic..], signature);
        match call {
            None => Expr::Error { span },
            Some((lets, call)) => with_lets(lets, call, span),
        }
    }

    /// Lowers the arguments of a call of `callee`, which takes `signature`'s
    /// keyword parameters after its required ones, all of kinds
    /// `param_kinds` and, where they are typed callables, of signatures
    /// `param_sigs`, to one argument per parameter in parameter order.
    /// `positional` are the call's positional arguments, already lowered.
    ///
    /// The order the call evaluates its arguments in is the one [`keywords`]
    /// documents: positional arguments and the keyword arguments passed, in
    /// source order, then each missing keyword's default, in declaration
    /// order. When that is not parameter order, the values go through
    /// hidden locals, whose `let`s come back for the call to sit in.
    ///
    /// Returns `None`, having reported it, for a call with the wrong number
    /// of positional arguments or a keyword the callee does not take or
    /// passed twice.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_keyword_args(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        signature: &KeywordSignature,
        param_kinds: &[Option<ValueKind>],
        param_sigs: &[Option<CallableSignature>],
        mut positional: Vec<Expr>,
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Option<(Vec<Let>, Vec<Expr>)> {
        let mut valid = true;
        if positional.len() != signature.required {
            ctx.diagnostics.push(Self::arity_mismatch(
                callee,
                signature.required,
                positional.len(),
                span,
            ));
            valid = false;
        }
        // The keyword argument passed for each keyword parameter, by index.
        let mut supplied = vec![None; signature.keywords.len()];
        for (index, keyword) in keywords.iter().enumerate() {
            match signature.position(&keyword.name) {
                None => {
                    ctx.diagnostics
                        .push(Self::unexpected_keyword(callee, keyword));
                    valid = false;
                }
                Some(position) if supplied[position].is_some() => {
                    ctx.diagnostics.push(
                        Diagnostic::error(keyword.span, DiagnosticCode::DuplicateKeywordArgument)
                            .with_arg(DiagnosticArg::text("keyword", keyword.name.clone())),
                    );
                    valid = false;
                }
                Some(position) => supplied[position] = Some(index),
            }
        }
        let mut passed = keywords
            .iter()
            .map(|keyword| {
                let expected = signature
                    .position(&keyword.name)
                    .and_then(|position| param_sigs.get(signature.required + position))
                    .and_then(Option::as_ref);
                Some(
                    self.lower_method_against(ctx, &keyword.value, expected)
                        .unwrap_or_else(|| self.lower_expr(ctx, &keyword.value)),
                )
            })
            .collect::<Vec<_>>();
        if !valid {
            return None;
        }
        adapt_literal_args(&mut positional, param_kinds.iter().map(Option::as_ref));
        // Each argument is checked where it meets its parameter's declared
        // type, before any keyword's default function sees it. A callable
        // parameter's signature is the call's to check.
        let narrow = |this: &Self, value: &mut Expr, kind: Option<&ValueKind>| {
            if let Some(kind) = kind.filter(|kind| **kind != ValueKind::Callable) {
                let taken = core::mem::replace(value, Expr::Error { span: value.span() });
                *value = this.narrow(taken, *kind, None);
            }
        };
        for (value, kind) in positional.iter_mut().zip(param_kinds) {
            narrow(self, value, kind.as_ref());
        }
        for (position, index) in supplied.iter().enumerate() {
            if let Some(index) = index
                && let Some(value) = passed[*index].as_mut()
            {
                let kind = param_kinds
                    .get(signature.required + position)
                    .and_then(Option::as_ref);
                adapt_literal_args(core::slice::from_mut(value), [kind]);
                narrow(self, value, kind);
            }
        }
        let runs_defaults = signature
            .keywords
            .iter()
            .zip(&supplied)
            .any(|(slot, supplied)| {
                supplied.is_none() && matches!(slot.default, KeywordDefault::Function(_))
            });
        let in_order = supplied
            .iter()
            .flatten()
            .zip(supplied.iter().flatten().skip(1))
            .all(|(earlier, later)| earlier < later);
        if !runs_defaults && in_order {
            let mut args = positional;
            for (slot, index) in signature.keywords.iter().zip(&supplied) {
                args.push(match index {
                    Some(index) => passed[*index].take()?,
                    None => self.keyword_default_value(slot, span),
                });
            }
            return Some((Vec::new(), args));
        }
        let mut lets = Vec::new();
        let required = positional
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                let name = format!("{callee} #arg {index}@{}", span.start);
                self.hidden_read(ctx, &mut lets, id, &name, value, span)
            })
            .collect::<Vec<_>>();
        let mut values = vec![None; signature.keywords.len()];
        for (index, value) in passed.into_iter().enumerate() {
            let Some(position) = supplied.iter().position(|passed| *passed == Some(index)) else {
                continue;
            };
            let name = format!("{callee} #key {}@{}", keywords[index].name, span.start);
            values[position] = Some(self.hidden_read(ctx, &mut lets, id, &name, value?, span));
        }
        for (position, slot) in signature.keywords.iter().enumerate() {
            if values[position].is_some() {
                continue;
            }
            let value = match &slot.default {
                KeywordDefault::Unsupplied | KeywordDefault::Missing => {
                    self.keyword_default_value(slot, span)
                }
                KeywordDefault::Function(default) => {
                    let function = self.resolve_function(default)?.clone();
                    let mut args = required.clone();
                    args.extend(values[..position].iter().flatten().cloned());
                    let args = self.limit_args(args, &function.param_kinds, &function.param_ranges);
                    let call = Expr::DirectCall {
                        function: function.id,
                        args,
                        span,
                    };
                    let name = format!("{callee} #key {}@{}", slot.name, span.start);
                    self.hidden_read(ctx, &mut lets, id, &name, call, span)
                }
            };
            values[position] = Some(value);
        }
        let mut args = required;
        args.extend(values.into_iter().flatten());
        Some((lets, args))
    }

    /// The value a call passes for the keyword `slot` it does not pass, when
    /// `slot` has no default function.
    pub(super) fn keyword_default_value(&self, slot: &keywords::KeywordSlot, span: Span) -> Expr {
        match slot.default {
            KeywordDefault::Missing => Expr::Error { span },
            _ => self.unsupplied(span),
        }
    }

    /// Binds `value` to the hidden local `name`, adding its `let` to `lets`,
    /// and returns a read of it.
    pub(super) fn hidden_read(
        &mut self,
        ctx: &mut FunctionContext,
        lets: &mut Vec<Let>,
        id: AstNodeId,
        name: &str,
        value: Expr,
        span: Span,
    ) -> Expr {
        // A read has its value's span, so a check of the argument points
        // at what the call passed.
        let read_span = match &value {
            Expr::DirectCall { .. } => span,
            value => value.span(),
        };
        let binding = self.bind_hidden_local(ctx, id, name, value, span);
        let local = binding.local;
        lets.push(binding);
        Expr::Local {
            local,
            result_kind: ctx.local_kind(local),
            callable_signature: ctx.local_callable_signature(local),
            span: read_span,
        }
    }

    /// Lowers a call of the function `symbol` with `lowered_args`, keyword
    /// arguments already in their parameters' places.
    pub(super) fn lower_function_call(
        &self,
        ctx: &mut FunctionContext,
        symbol: &FunctionSymbol,
        mut lowered_args: Vec<Expr>,
        callee: &str,
        span: Span,
    ) -> Expr {
        // A function taking `#rest` gets the arguments after its required
        // ones in a vector the call makes.
        if symbol.rest {
            if lowered_args.len() < symbol.required() {
                ctx.diagnostics.push(Self::too_few_arguments(
                    callee,
                    symbol.required(),
                    lowered_args.len(),
                    span,
                ));
                return Expr::Error { span };
            }
            lowered_args = self.pack_rest_args(lowered_args, symbol.required(), span);
        }
        if symbol.arity() == lowered_args.len() {
            adapt_literal_args(&mut lowered_args, symbol.param_kinds.iter().map(Some));
            self.narrow_args(
                &mut lowered_args,
                &symbol.param_kinds,
                &symbol.param_callable_sigs,
            );
            for (index, (arg, expected)) in lowered_args.iter().zip(&symbol.param_kinds).enumerate()
            {
                let actual = self.expr_kind(arg);
                if !self.kinds_match(*expected, actual) {
                    ctx.diagnostics.push(
                        Diagnostic::error(arg.span(), DiagnosticCode::FunctionArgumentTypeMismatch)
                            .with_arg(DiagnosticArg::text("function", callee.to_string()))
                            .with_arg(DiagnosticArg::unsigned(
                                "argument_index",
                                u64::try_from(index + 1).unwrap_or(u64::MAX),
                            ))
                            .with_arg(DiagnosticArg::text("expected", self.kind_name(*expected)))
                            .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                    );
                }
                if let Some(expected) = symbol
                    .param_callable_sigs
                    .get(index)
                    .and_then(|signature| signature.as_ref())
                    && let actual_signature = self.expr_callable_signature(arg)
                    && !self.callable_signatures_match(Some(expected), actual_signature.as_ref())
                {
                    let diagnostic = self
                        .callable_variance_diagnostic(
                            arg.span(),
                            expected,
                            actual_signature.as_ref(),
                        )
                        .unwrap_or_else(|| {
                            Diagnostic::error(
                                arg.span(),
                                DiagnosticCode::FunctionArgumentTypeMismatch,
                            )
                            .with_arg(DiagnosticArg::text("function", callee.to_string()))
                            .with_arg(DiagnosticArg::unsigned(
                                "argument_index",
                                u64::try_from(index + 1).unwrap_or(u64::MAX),
                            ))
                            .with_arg(DiagnosticArg::text(
                                "expected",
                                self.callable_signature_name(expected),
                            ))
                            .with_arg(DiagnosticArg::text(
                                "actual",
                                actual_signature.as_ref().map_or_else(
                                    || self.kind_name(actual),
                                    |signature| self.callable_signature_name(signature),
                                ),
                            ))
                        });
                    ctx.diagnostics.push(diagnostic);
                }
            }
            // The caller checks each argument for a limited
            // parameter, where typing usually knows its range.
            let args = self.limit_args(lowered_args, &symbol.param_kinds, &symbol.param_ranges);
            return Expr::DirectCall {
                function: symbol.id,
                args,
                span,
            };
        }
        ctx.diagnostics.push(
            Diagnostic::error(span, DiagnosticCode::FunctionArityMismatch)
                .with_arg(DiagnosticArg::text("callee", callee.to_string()))
                .with_arg(DiagnosticArg::unsigned(
                    "expected_count",
                    u64::try_from(symbol.arity()).unwrap_or(u64::MAX),
                ))
                .with_arg(DiagnosticArg::unsigned(
                    "actual_count",
                    u64::try_from(lowered_args.len()).unwrap_or(u64::MAX),
                )),
        );
        Expr::Error { span }
    }

    /// Lowers a send of the generic `symbol` names to `args`, checking them
    /// against its parameters.
    pub(super) fn lower_generic_send(
        &self,
        ctx: &mut FunctionContext,
        symbol: &GenericSymbol,
        mut args: Vec<Expr>,
        callee: &str,
        span: Span,
    ) -> Expr {
        if symbol.arity() != args.len() {
            ctx.diagnostics.push(Self::arity_mismatch(
                callee,
                symbol.arity(),
                args.len(),
                span,
            ));
            return Expr::Error { span };
        }
        adapt_literal_args(&mut args, symbol.param_kinds.iter().map(Option::as_ref));
        self.narrow_generic_args(&mut args, &symbol.param_kinds);
        for (index, (arg, declared)) in args.iter().zip(&symbol.param_kinds).enumerate() {
            ctx.diagnostics
                .extend(self.generic_argument_diagnostic(arg, symbol.id, index, *declared));
        }
        // Every send checks its arguments for limited parameters, so methods
        // may assume the ranges.
        let kinds = symbol
            .param_kinds
            .iter()
            .map(|kind| kind.unwrap_or(ValueKind::Any))
            .collect::<Vec<_>>();
        let args = self.limit_args(args, &kinds, &symbol.param_ranges);
        Expr::GenericCall {
            site: SiteId::PENDING,
            generic: symbol.id,
            args,
            span,
        }
    }

    /// The diagnostic for a keyword argument `callee` does not take.
    pub(super) fn unexpected_keyword(callee: &str, keyword: &ast::KeywordArg) -> Diagnostic {
        Diagnostic::error(keyword.span, DiagnosticCode::UnexpectedKeywordArgument)
            .with_arg(DiagnosticArg::text("callee", callee.to_string()))
            .with_arg(DiagnosticArg::text("keyword", keyword.name.clone()))
    }

    /// The diagnostic for a call of `callee` with `actual` arguments where
    /// it takes `expected`.
    /// The error for a call passing `actual` arguments to `callee`, which
    /// takes `#rest` after `required` ones.
    pub(super) fn too_few_arguments(
        callee: &str,
        required: usize,
        actual: usize,
        span: Span,
    ) -> Diagnostic {
        Diagnostic::error(span, DiagnosticCode::FunctionTooFewArguments)
            .with_arg(DiagnosticArg::text("callee", callee))
            .with_arg(DiagnosticArg::unsigned(
                "expected_count",
                u64::try_from(required).unwrap_or(u64::MAX),
            ))
            .with_arg(DiagnosticArg::unsigned(
                "actual_count",
                u64::try_from(actual).unwrap_or(u64::MAX),
            ))
    }

    /// `args` for a callee taking `required` arguments and then a `#rest`
    /// parameter: the required ones, then a `<vector>` of the others, which
    /// is constant as a vector literal is. Dylan's rest sequence is not
    /// for the callee to modify.
    pub(super) fn pack_rest_args(
        &self,
        mut args: Vec<Expr>,
        required: usize,
        span: Span,
    ) -> Vec<Expr> {
        let rest = args.split_off(required.min(args.len()));
        let rest_span = match (rest.first(), rest.last()) {
            (Some(first), Some(last)) => first.span().cover(last.span()),
            _ => Span::new(span.end, span.end),
        };
        args.push(Expr::VectorLiteral {
            elements: rest,
            class: self
                .builtin_value_class(BuiltinValueClass::Vector)
                .unwrap_or(ClassId(u32::MAX)),
            span: rest_span,
        });
        args
    }

    pub(super) fn arity_mismatch(
        callee: &str,
        expected: usize,
        actual: usize,
        span: Span,
    ) -> Diagnostic {
        Diagnostic::error(span, DiagnosticCode::FunctionArityMismatch)
            .with_arg(DiagnosticArg::text("callee", callee.to_string()))
            .with_arg(DiagnosticArg::unsigned(
                "expected_count",
                u64::try_from(expected).unwrap_or(u64::MAX),
            ))
            .with_arg(DiagnosticArg::unsigned(
                "actual_count",
                u64::try_from(actual).unwrap_or(u64::MAX),
            ))
    }

    pub(super) fn lower_applied_generic_callable_call(
        &self,
        ctx: &mut FunctionContext,
        target: Expr,
        generic: GenericFunctionId,
        mut args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        let Some(symbol) = self.generic_symbols.get(generic.0 as usize) else {
            return Expr::Error { span };
        };
        if symbol.arity() != args.len() {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::FunctionArityMismatch)
                    .with_arg(DiagnosticArg::text("callee", symbol.name.clone()))
                    .with_arg(DiagnosticArg::unsigned(
                        "expected_count",
                        u64::try_from(symbol.arity()).unwrap_or(u64::MAX),
                    ))
                    .with_arg(DiagnosticArg::unsigned(
                        "actual_count",
                        u64::try_from(args.len()).unwrap_or(u64::MAX),
                    )),
            );
            return Expr::Error { span };
        }
        adapt_literal_args(&mut args, symbol.param_kinds.iter().map(Option::as_ref));
        self.narrow_generic_args(&mut args, &symbol.param_kinds);
        for (index, (arg, declared)) in args.iter().zip(&symbol.param_kinds).enumerate() {
            ctx.diagnostics
                .extend(self.generic_argument_diagnostic(arg, generic, index, *declared));
        }
        Expr::CallableCall {
            callable: Box::new(target),
            args,
            arguments: CallArguments::Each,
            arg_kinds: (0..symbol.arity())
                .map(|index| self.generic_callable_arg_kind(generic, index))
                .collect(),
            keywords: Vec::new(),
            result_kinds: symbol.return_kinds.clone(),
            result_callable_sigs: symbol.return_callable_sigs.clone(),
            span,
        }
    }

    /// Lowers a call of a binding whose value is statically `callable`, a
    /// function or generic, as a call of the definition itself: the same
    /// direct call or send, keywords and defaults included, that a call of
    /// its name makes. Reading a binding has no effect to keep, and a
    /// binding of that type always holds that definition. Returns `None`
    /// for a slot accessor, which is called through its value.
    pub(super) fn lower_known_binding_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callable: KnownCallable,
        args: &[ast::Expr],
        keywords: &[ast::KeywordArg],
        span: Span,
    ) -> Option<Expr> {
        let name = match callable {
            KnownCallable::DirectFunction(function) => {
                self.functions.get(function.0 as usize)?.name.clone()
            }
            KnownCallable::GenericFunction(generic) => {
                self.generic_symbols.get(generic.0 as usize)?.name.clone()
            }
        };
        // A built-in's value calls the built-in, inline where a call of its
        // name would be.
        let built_in = match callable {
            KnownCallable::DirectFunction(function) => {
                function.0 as usize >= self.program_functions
            }
            KnownCallable::GenericFunction(generic) => {
                self.built_in_generics.iter().any(|(_, id)| *id == generic)
            }
        };
        if built_in {
            return Some(self.lower_built_in_call(ctx, id, &name, args, keywords, None, span));
        }
        // A slot's getter reads a receiver of the slot's class directly.
        if let KnownCallable::GenericFunction(generic) = callable
            && self.slot_getter(&name) == Some(generic)
            && let [receiver] = args
            && keywords.is_empty()
        {
            let receiver = self.lower_expr(ctx, receiver);
            return Some(self.lower_accessor_call(ctx, receiver, &name, span));
        }
        if let Some(function) = self
            .collection_generics
            .iter()
            .find(|(_, id)| matches!(callable, KnownCallable::GenericFunction(generic) if generic == *id))
            .map(|(function, _)| *function)
        {
            return Some(self.lower_collection_call(ctx, id, function, args, keywords, span));
        }
        if let Some(signature) = self.keyword_signature(&name).cloned() {
            return Some(self.lower_keyword_call(ctx, id, &name, &signature, args, keywords, span));
        }
        for keyword in keywords {
            ctx.diagnostics
                .push(Self::unexpected_keyword(&name, keyword));
        }
        let signatures = match callable {
            KnownCallable::DirectFunction(function) => self
                .functions
                .get(function.0 as usize)
                .map(|symbol| symbol.param_callable_sigs.clone())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let lowered = self.lower_args_against(ctx, args, &signatures);
        Some(match callable {
            KnownCallable::DirectFunction(function) => {
                let symbol = self.functions.get(function.0 as usize)?.clone();
                self.lower_function_call(ctx, &symbol, lowered, &name, span)
            }
            KnownCallable::GenericFunction(generic) => {
                let symbol = self.generic_symbols.get(generic.0 as usize)?.clone();
                self.lower_generic_send(ctx, &symbol, lowered, &name, span)
            }
        })
    }

    /// Lowers a call through the value `target` evaluates to, as Dylan
    /// calls any operand: a local or captured binding named `binding`,
    /// whatever module-level definition of the name it shadows, or any
    /// other operand (`binding` is `None`), such as `f(1)(2)`. A callable
    /// value, a function or generic it names statically, and a
    /// generic-function object are called through the value, typed when
    /// its signature is known. An `<object>` is checked to be a
    /// `<function>`, as a declaration would check it, and called untyped.
    /// A value of any other type cannot be called.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_value_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        binding: Option<&str>,
        target: Expr,
        args: Vec<Expr>,
        keywords: &[ast::KeywordArg],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        let callee = binding.unwrap_or(VALUE_CALLEE);
        match self.expr_kind(&target) {
            ValueKind::Callable | ValueKind::KnownCallable(_) => self.lower_callable_value_call(
                ctx,
                id,
                callee,
                target,
                args,
                keywords,
                expected_results,
                span,
            ),
            ValueKind::Any => {
                let target = self.narrow(target, ValueKind::Callable, None);
                self.lower_callable_value_call(
                    ctx,
                    id,
                    callee,
                    target,
                    args,
                    keywords,
                    expected_results,
                    span,
                )
            }
            ValueKind::GenericFunctionObject(generic) => {
                for keyword in keywords {
                    ctx.diagnostics
                        .push(Self::unexpected_keyword(callee, keyword));
                }
                self.lower_applied_generic_callable_call(ctx, target, generic, args, span)
            }
            ValueKind::Error => Expr::Error { span },
            actual => {
                let diagnostic = match binding {
                    Some(local) => Diagnostic::error(span, DiagnosticCode::LocalNotCallable)
                        .with_arg(DiagnosticArg::text("local", local.to_string())),
                    None => Diagnostic::error(target.span(), DiagnosticCode::ValueNotCallable),
                };
                ctx.diagnostics.push(
                    diagnostic.with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                );
                Expr::Error { span }
            }
        }
    }

    /// Lowers a call through the callable value `target` with the
    /// positional arguments `args`, already lowered, and the keyword
    /// arguments `keywords`, of the call `id` that names the value `callee`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_callable_value_call(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        callee: &str,
        target: Expr,
        args: Vec<Expr>,
        keywords: &[ast::KeywordArg],
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        if keywords.is_empty() {
            return self.lower_applied_dynamic_callable_call(
                ctx,
                target,
                args,
                false,
                Vec::new(),
                expected_results,
                span,
            );
        }
        let mut valid = true;
        for (index, keyword) in keywords.iter().enumerate() {
            if keywords[..index]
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
        let signature = self.callable_signature_of(&target);
        if let Some(signature) = &signature {
            for keyword in keywords {
                if !signature
                    .keywords
                    .iter()
                    .any(|known| known.name == keyword.name)
                {
                    ctx.diagnostics
                        .push(Self::unexpected_keyword(callee, keyword));
                    valid = false;
                }
            }
        }
        let scope = ctx.scope_start();
        let values = keywords
            .iter()
            .map(|keyword| self.lower_expr(ctx, &keyword.value))
            .collect::<Vec<_>>();
        if !valid {
            ctx.hide_locals_from(scope);
            return Expr::Error { span };
        }
        let Some(signature) = signature else {
            // An untyped callable takes the keywords as the call passes
            // them, in source order; its entry finds out which it takes.
            let mut args = args;
            args.extend(values);
            let names = keywords
                .iter()
                .map(|keyword| keyword.name.clone())
                .collect();
            ctx.hide_locals_from(scope);
            return self.lower_applied_dynamic_callable_call(
                ctx,
                target,
                args,
                false,
                names,
                expected_results,
                span,
            );
        };
        // A typed callable takes every keyword of its signature, in
        // declaration order: the call passes `$unsupplied` for those it
        // does not pass, and evaluates what it passes in source order.
        for (keyword, value) in keywords.iter().zip(&values) {
            let Some(known) = signature
                .keywords
                .iter()
                .find(|known| known.name == keyword.name)
            else {
                continue;
            };
            let actual = self.expr_kind(value);
            if !self.kinds_match(known.kind, actual) {
                ctx.diagnostics.push(
                    Diagnostic::error(value.span(), DiagnosticCode::KeywordArgumentTypeMismatch)
                        .with_arg(DiagnosticArg::text("callee", callee.to_string()))
                        .with_arg(DiagnosticArg::text("keyword", keyword.name.clone()))
                        .with_arg(DiagnosticArg::text("expected", self.kind_name(known.kind)))
                        .with_arg(DiagnosticArg::text("actual", self.kind_name(actual))),
                );
            }
        }
        let positions = keywords
            .iter()
            .filter_map(|keyword| {
                signature
                    .keywords
                    .iter()
                    .position(|known| known.name == keyword.name)
            })
            .collect::<Vec<_>>();
        let in_order = positions.windows(2).all(|pair| pair[0] < pair[1]);
        let mut lets = Vec::new();
        let (mut args, mut values) = (args, values);
        if !in_order {
            args = args
                .into_iter()
                .enumerate()
                .map(|(index, value)| {
                    let name = format!("{callee} #arg {index}@{}", span.start);
                    self.hidden_read(ctx, &mut lets, id, &name, value, span)
                })
                .collect();
            values = values
                .into_iter()
                .zip(keywords)
                .map(|(value, keyword)| {
                    let name = format!("{callee} #key {}@{}", keyword.name, span.start);
                    self.hidden_read(ctx, &mut lets, id, &name, value, span)
                })
                .collect();
        }
        let mut slots = signature.keywords.iter().map(|_| None).collect::<Vec<_>>();
        for (position, value) in positions.into_iter().zip(values) {
            slots[position] = Some(value);
        }
        args.extend(
            slots
                .into_iter()
                .map(|slot| slot.unwrap_or_else(|| self.keyword_absent(span))),
        );
        ctx.hide_locals_from(scope);
        let call = self.lower_applied_dynamic_callable_call(
            ctx,
            target,
            args,
            true,
            Vec::new(),
            expected_results,
            span,
        );
        with_lets(lets, call, span)
    }

    /// The signature of the callable `target` evaluates to, when known:
    /// its own, or that of the function or generic it is statically.
    pub(super) fn callable_signature_of(&self, target: &Expr) -> Option<CallableSignature> {
        self.expr_callable_signature(target)
            .or_else(|| match self.expr_kind(target) {
                ValueKind::KnownCallable(callable) => self.known_callable_signature(callable),
                _ => None,
            })
    }

    /// Lowers a call through `target` with `args`. For a typed callable,
    /// `with_keywords` says whether `args` end with one argument per
    /// keyword of its signature; otherwise the call passes none, and the
    /// value fills each default. For an untyped one, the last `untyped_keywords.len()` of
    /// `args` pass those keywords.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_applied_dynamic_callable_call(
        &self,
        ctx: &mut FunctionContext,
        target: Expr,
        mut args: Vec<Expr>,
        with_keywords: bool,
        untyped_keywords: Vec<String>,
        expected_results: Option<&[ValueKind]>,
        span: Span,
    ) -> Expr {
        if let Some(signature) = self.callable_signature_of(&target) {
            // Keyword arguments, `$unsupplied` for those the call does not
            // pass, follow the positional ones.
            let keyword_count = signature.keywords.len();
            let keyword_args = if with_keywords {
                args.split_off(args.len().saturating_sub(keyword_count))
            } else {
                (0..keyword_count)
                    .map(|_| self.keyword_absent(span))
                    .collect()
            };
            // A value taking `#rest` gets the arguments after its required
            // ones in a vector the call makes.
            let arguments = if signature.rest {
                if args.len() < signature.required() {
                    ctx.diagnostics.push(Self::too_few_arguments(
                        VALUE_CALLEE,
                        signature.required(),
                        args.len(),
                        span,
                    ));
                    return Expr::Error { span };
                }
                args = self.pack_rest_args(args, signature.required(), span);
                CallArguments::Rest
            } else {
                CallArguments::Each
            };
            if signature.params.len() != args.len() {
                ctx.diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::FunctionArityMismatch)
                        .with_arg(DiagnosticArg::text("callee", VALUE_CALLEE))
                        .with_arg(DiagnosticArg::unsigned(
                            "expected_count",
                            u64::try_from(signature.params.len()).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::unsigned(
                            "actual_count",
                            u64::try_from(args.len()).unwrap_or(u64::MAX),
                        )),
                );
                return Expr::Error { span };
            }
            adapt_literal_args(&mut args, signature.params.iter().map(Some));
            self.narrow_args(&mut args, &signature.params, &signature.param_sigs);
            for (index, (arg, expected)) in args.iter().zip(&signature.params).enumerate() {
                let actual = self.expr_kind(arg);
                let mismatch = |expected: String, actual: String| {
                    Diagnostic::error(arg.span(), DiagnosticCode::FunctionArgumentTypeMismatch)
                        .with_arg(DiagnosticArg::text("function", VALUE_CALLEE))
                        .with_arg(DiagnosticArg::unsigned(
                            "argument_index",
                            u64::try_from(index + 1).unwrap_or(u64::MAX),
                        ))
                        .with_arg(DiagnosticArg::text("expected", expected))
                        .with_arg(DiagnosticArg::text("actual", actual))
                };
                if !self.kinds_match(*expected, actual) {
                    ctx.diagnostics
                        .push(mismatch(self.kind_name(*expected), self.kind_name(actual)));
                } else if let Some(expected) = signature.param_sig(index) {
                    ctx.diagnostics.extend(self.callable_value_diagnostic(
                        arg.span(),
                        expected,
                        actual,
                        self.expr_callable_signature(arg).as_ref(),
                        mismatch,
                    ));
                }
            }
            args.extend(keyword_args);
            // A block's exit procedure never returns, so nothing relies on
            // its results.
            if ctx.is_block_exit(&target) {
                let result_len = signature.results.len();
                return Expr::CallableCall {
                    callable: Box::new(target),
                    args,
                    arguments: CallArguments::Each,
                    arg_kinds: signature.params,
                    keywords: Vec::new(),
                    result_kinds: signature.results,
                    result_callable_sigs: vec![None; result_len],
                    span,
                };
            }
            // Otherwise the call is a typed one: lowering calls the value's
            // typed entry with the signature's register types, which static
            // typing, and the adapter an untyped callable gets where it
            // enters typed code, make agree with the entry. Every class shares
            // the `object` register type, so class results are cast as for an
            // untyped call, and a limited result is checked against its range.
            // Arguments need nothing here: the callee's indirect entry checks
            // the classes and ranges it relies on.
            return self
                .checked_callable_call(
                    ctx,
                    target,
                    args,
                    arguments,
                    signature,
                    Self::signature_result_check,
                    span,
                )
                .unwrap_or_else(|diagnostic| {
                    ctx.diagnostics.push(diagnostic);
                    Expr::Error { span }
                });
        }
        // As in Dylan, the call's values are `<object>`s: where nothing
        // narrower is expected, it keeps one.
        let result_kinds = expected_results.unwrap_or(&[ValueKind::Any]);
        // An untyped callable's register kinds come from the call site, and
        // nothing about the callee backs them. Lowering calls the value's
        // typed entry when its signature has exactly this call's shape, and
        // otherwise its boxed entry, unboxing each result where it lands.
        // Either way the registers only carry `object` for classes, so a
        // `<square>` arrives where the context wants a `<circle>`: each
        // result crosses at the widest kind its register can carry and is
        // checked back to the context's kind, a limited integer by a range
        // conversion, a class by a cast. Both are ordinary check sites, so
        // soft typing sees (and may later prove) them. Arguments go at the
        // caller's kinds, limited integers widened; the callee's entry checks
        // what it relies on, since only it knows.
        let as_integer = |kind: ValueKind| match kind {
            ValueKind::I32 | ValueKind::U32 => ValueKind::I64,
            kind => kind,
        };
        let positional = args.len().saturating_sub(untyped_keywords.len());
        let arg_kinds = args[..positional]
            .iter()
            .map(|arg| as_integer(self.expr_kind(arg)))
            .collect::<Vec<_>>();
        let mut called = CallableSignature::flat(arg_kinds, result_kinds.to_vec());
        called.keywords = untyped_keywords
            .into_iter()
            .map(|name| CallableKeyword {
                name,
                kind: ValueKind::Any,
            })
            .collect();
        self.checked_callable_call(
            ctx,
            target,
            args,
            CallArguments::Each,
            called,
            Self::untyped_result_check,
            span,
        )
        .unwrap_or_else(|diagnostic| {
            ctx.diagnostics.push(diagnostic);
            Expr::Error { span }
        })
    }

    /// Builds a call through a `<callable>` value as `called`: arguments at
    /// its parameter kinds, and results the call site relies on as its result
    /// kinds, each checked as `check` says. A typed callable result is called
    /// as `called` declares; calls through it check what they rely on in
    /// turn.
    ///
    /// The call itself produces each result at its check's wire kind, and
    /// [`Self::check_values`] checks them. When no check can establish a
    /// result, this returns a [`DiagnosticCode::UncheckedCallableResult`]
    /// error.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn checked_callable_call(
        &self,
        ctx: &mut FunctionContext,
        target: Expr,
        args: Vec<Expr>,
        arguments: CallArguments,
        called: CallableSignature,
        check: fn(&Self, ValueKind, Option<IntRange>) -> Option<CallableResultCheck>,
        span: Span,
    ) -> Result<Expr, Diagnostic> {
        let Some(checks) = called
            .results
            .iter()
            .enumerate()
            .map(|(index, kind)| check(self, *kind, called.result_range(index)))
            .collect::<Option<Vec<_>>>()
        else {
            return Err(
                Diagnostic::error(span, DiagnosticCode::UncheckedCallableResult).with_arg(
                    DiagnosticArg::text("expected", self.result_kinds_name(&called.results)),
                ),
            );
        };
        // Keyword arguments cross boxed: the value's entry checks each, and
        // fills the default of one passed as `$unsupplied`.
        let mut arg_kinds = called.params.clone();
        arg_kinds.extend(called.keywords.iter().map(|_| ValueKind::Any));
        let call = Expr::CallableCall {
            callable: Box::new(target),
            args,
            arguments,
            arg_kinds,
            keywords: called
                .keywords
                .iter()
                .map(|keyword| keyword.name.clone())
                .collect(),
            result_callable_sigs: called.result_sigs.clone(),
            result_kinds: checks.iter().map(CallableResultCheck::wire_kind).collect(),
            span,
        };
        Ok(self.check_values(
            ctx,
            call,
            &checks,
            &called.results,
            &called.result_sigs,
            "callable-result",
            span,
        ))
    }

    /// Checks each value `values` produces, at its check's wire kind, back
    /// to `kinds`: a single checked value is wrapped in its check, an
    /// ordinary site soft typing records and may later prove; several are
    /// bound to temporaries of a block that checks each. `sigs` are the
    /// values' callable signatures, and `tag` names the temporaries'
    /// definitions.
    #[expect(
        clippy::too_many_arguments,
        reason = "the values, their checks, and what they are checked back to"
    )]
    pub(super) fn check_values(
        &self,
        ctx: &mut FunctionContext,
        values: Expr,
        checks: &[CallableResultCheck],
        kinds: &[ValueKind],
        sigs: &[Option<CallableSignature>],
        tag: &str,
        span: Span,
    ) -> Expr {
        if let [check] = checks {
            return check.apply(values, span);
        }
        if checks
            .iter()
            .all(|check| matches!(check, CallableResultCheck::Trusted(_)))
        {
            return values;
        }
        let sig = |index: usize| sigs.get(index).cloned().flatten();
        // Each value is checked on its own, so the values are bound to
        // temporaries no source name can reach.
        let scope = ctx.scope_start();
        let temporaries = checks
            .iter()
            .enumerate()
            .map(|(index, check)| {
                ctx.add_local(
                    DefinitionId::new(
                        self.source_file,
                        DefinitionKind::Local,
                        "$result",
                        &format!("{tag}:{}:{}:{index}", span.start, span.end),
                    ),
                    format!("$result{index}"),
                    check.wire_kind(),
                    sig(index),
                    span,
                )
            })
            .collect::<Vec<_>>();
        ctx.hide_locals_from(scope);
        let checked = temporaries
            .iter()
            .zip(checks)
            .enumerate()
            .map(|(index, (local, check))| {
                let value = Expr::Local {
                    local: *local,
                    result_kind: check.wire_kind(),
                    callable_signature: sig(index),
                    span,
                };
                check.apply(value, span)
            })
            .collect();
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(Let {
                    local: temporaries[0],
                    locals: temporaries,
                    value: values,
                    span,
                })],
                result: Expr::Values {
                    values: checked,
                    result_kinds: kinds.to_vec(),
                    span,
                },
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Wraps `value` in a check against `range` when it reaches a
    /// declaration of a `limited(<integer>, ...)` type of `kind`: an
    /// argument for a limited parameter, a `let` binding, a slot value, or a
    /// constant. A value that is not an integer has already been reported.
    pub(super) fn limit_value(
        &self,
        value: Expr,
        kind: ValueKind,
        range: Option<IntRange>,
    ) -> Expr {
        let integer = NumericKind::of(self.expr_kind(&value)).is_some_and(NumericKind::is_integer);
        match range {
            Some(range) if kind == ValueKind::I64 && integer => {
                let span = value.span();
                Expr::CheckRange {
                    value: Box::new(value),
                    range,
                    site: SiteId::PENDING,
                    explicit: false,
                    span,
                }
            }
            _ => value,
        }
    }

    /// Checks each of `args` that reaches a limited parameter of `kinds`
    /// against its range; see [`Self::limit_value`].
    pub(super) fn limit_args(
        &self,
        args: Vec<Expr>,
        kinds: &[ValueKind],
        ranges: &[Option<IntRange>],
    ) -> Vec<Expr> {
        args.into_iter()
            .enumerate()
            .map(|(index, arg)| {
                let kind = kinds.get(index).copied().unwrap_or(ValueKind::Error);
                self.limit_value(arg, kind, ranges.get(index).copied().flatten())
            })
            .collect()
    }

    /// Checks a definition's `body` result against the `ranges` that limit
    /// its `kinds`, so callers may assume them, and returns the result kinds
    /// it then has; see [`Self::check_values`].
    ///
    /// Any integer result is checked: an `<i32>` or `<u32>` whose own range
    /// is not within the limit widens to the `<integer>` the check yields,
    /// as a method's result may when its generic declares a limited one.
    /// Results whose kind is in error are left alone.
    pub(super) fn check_result_ranges(
        &self,
        ctx: &mut FunctionContext,
        body: &mut Block,
        kinds: &[ValueKind],
        sigs: &[Option<CallableSignature>],
        ranges: &[Option<IntRange>],
    ) -> Vec<ValueKind> {
        if ranges.iter().all(Option::is_none) || result_kinds_contain_error(kinds) {
            return kinds.to_vec();
        }
        let checks = kinds
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let own = NumericKind::of(*kind)
                    .filter(|kind| kind.is_integer())
                    .map(integer_range_of);
                match (ranges.get(index).copied().flatten(), own) {
                    (Some(range), Some(own)) if !range.includes(own) => {
                        CallableResultCheck::Range(range)
                    }
                    _ => CallableResultCheck::Trusted(*kind),
                }
            })
            .collect::<Vec<_>>();
        if checks
            .iter()
            .all(|check| matches!(check, CallableResultCheck::Trusted(_)))
        {
            return kinds.to_vec();
        }
        let checked_kinds = checks
            .iter()
            .map(CallableResultCheck::wire_kind)
            .collect::<Vec<_>>();
        // A single limited result arrives as whatever integer the body
        // produced; several pass through temporaries of the body's kinds.
        let body_kinds = self.expr_kinds(&body.result);
        let checks = if let [check] = checks.as_slice() {
            vec![*check]
        } else {
            checks
                .iter()
                .zip(&body_kinds)
                .map(|(check, kind)| match check {
                    CallableResultCheck::Trusted(_) => CallableResultCheck::Trusted(*kind),
                    check => *check,
                })
                .collect()
        };
        let span = body.result.span();
        let result = core::mem::replace(&mut body.result, Expr::Error { span });
        body.result = self.check_values(
            ctx,
            result,
            &checks,
            &checked_kinds,
            sigs,
            "checked-result",
            span,
        );
        checked_kinds
    }

    /// Returns how one result of an untyped callable call reaches the call
    /// site's `kind`, or `None` when no runtime check can establish it.
    ///
    /// Unboxed numbers, booleans, `<object>` and callables are register
    /// types a typed entry returns at, and lowering unboxes them to that
    /// type from a boxed entry, checking the class. Every class shares the
    /// `object` register type, so a class result arrives as any object and
    /// is cast. Metaobject kinds name one class, generic, method or slot,
    /// which no cast can check.
    pub(super) fn untyped_result_check(
        &self,
        kind: ValueKind,
        _range: Option<IntRange>,
    ) -> Option<CallableResultCheck> {
        Some(match kind {
            ValueKind::I32 | ValueKind::U32 => {
                CallableResultCheck::Convert(NumericKind::of(kind).unwrap_or(NumericKind::Integer))
            }
            ValueKind::Object(class)
            | ValueKind::String(class)
            | ValueKind::Symbol(class)
            | ValueKind::Vector(class)
                if class != OBJECT_CLASS_ID =>
            {
                CallableResultCheck::Cast(class)
            }
            ValueKind::Union(union) => CallableResultCheck::Union(union),
            ValueKind::ClassObject(_)
            | ValueKind::GenericFunctionObject(_)
            | ValueKind::MethodObject(_)
            | ValueKind::SlotDescriptorObject { .. }
            | ValueKind::KnownCallable(_) => return None,
            kind => CallableResultCheck::Trusted(kind),
        })
    }

    /// Returns how one result of a call through a callable value of a
    /// declared signature reaches the signature's `kind`, or `None` when no
    /// runtime check can establish it.
    ///
    /// As [`Self::untyped_result_check`], except that a declared signature
    /// fixes a limited integer's register kind, which the typed entry
    /// returns at, and that a declared `limited(<integer>, ...)` result is
    /// checked against its range, as a class result is cast.
    pub(super) fn signature_result_check(
        &self,
        kind: ValueKind,
        range: Option<IntRange>,
    ) -> Option<CallableResultCheck> {
        match (kind, range) {
            (ValueKind::I32 | ValueKind::U32, _) => Some(CallableResultCheck::Trusted(kind)),
            (ValueKind::I64, Some(range)) => Some(CallableResultCheck::Range(range)),
            (kind, _) => self.untyped_result_check(kind, None),
        }
    }

    pub(super) fn generic_callable_arg_kind(
        &self,
        generic: GenericFunctionId,
        index: usize,
    ) -> ValueKind {
        let Some(generic) = self.generics.get(generic.0 as usize) else {
            return ValueKind::Error;
        };
        let boxed = self.generic_param_boxes_scalars(generic.id, index);
        match generic.param_kinds.get(index).copied().flatten() {
            Some(ValueKind::Any) if generic.dispatch_params.contains(&index) && !boxed => {
                ValueKind::Object(OBJECT_CLASS_ID)
            }
            Some(kind) => kind,
            None if generic.dispatch_params.contains(&index) && !boxed => {
                ValueKind::Object(OBJECT_CLASS_ID)
            }
            None => ValueKind::Any,
        }
    }
}
