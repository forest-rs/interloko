//! Generic function dispatchers, sends, and guarded link lowering.

use alloc::vec;
use alloc::vec::Vec;

use execution_tape::program::Reg;

use crate::sem;
use crate::syntax::Span;
use crate::typing;
use interloko_model::condition::TypeErrorKind;

use super::*;

impl<'module> BodyLowering<'module> {
    pub(super) fn for_dispatcher(
        module: &'module sem::Module,
        ids: &'module LowerIds,
        generic: &'module sem::GenericFunction,
    ) -> Self {
        let params: Vec<Param> = generic
            .params
            .iter()
            .enumerate()
            .map(|(index, name)| Param {
                source: None,
                name: name.clone(),
                kind: dispatcher_param_kind(module, generic, index),
                reg: register_at(index),
            })
            .collect();
        Self {
            module,
            ids,
            source_locals: &[],
            captures: &[],
            env: None,
            register_kinds: params.iter().map(|param| param.kind).collect(),
            params,
            locals: Vec::new(),
            instructions: Vec::new(),
            local_regs: Vec::new(),
            active_constants: Vec::new(),
            next_reg: register_at(generic.arity),
            next_label: 0,
            facts: None,
            owner: None,
            site_owner: None,
            checks: Vec::new(),
            closure: None,
            unboxed_locals: Vec::new(),
            exits: Vec::new(),
            proven_callables: Vec::new(),
            callable_joins: Vec::new(),
            direct_reads: Vec::new(),
        }
    }

    /// Sends to a generic function: the runtime selects the method, unless
    /// typing proved which one at `site` ([`Self::send_link`]).
    ///
    /// A dispatched parameter no method specializes on a scalar class takes
    /// a runtime object, not a boxed `<object>`. An argument that is a
    /// boxed `<object>` ([`ValueKind::Any`]) is unboxed to the object it
    /// holds after every argument is evaluated; when one holds a scalar
    /// instead, no method can apply, and the send signals its
    /// `<no-applicable-method>` here with the arguments as given.
    pub(super) fn send(
        &mut self,
        generic: &sem::GenericFunction,
        args: Vec<Value>,
        dsts: Vec<Reg>,
        span: Span,
        site: Option<sem::SiteId>,
    ) -> Result<(), LowerError> {
        let boxed = args
            .iter()
            .enumerate()
            .filter(|(index, arg)| {
                arg.kind == ValueKind::Any
                    && matches!(
                        dispatcher_param_kind(self.module, generic, *index),
                        ValueKind::Object(_)
                    )
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let mut regs = args.iter().map(|arg| arg.reg).collect::<Vec<_>>();
        if boxed.is_empty() {
            return self.send_regs(generic, regs, dsts, span, site);
        }
        let (scalar, join) = (self.alloc_label(), self.alloc_label());
        for index in boxed {
            let object = self.alloc(dispatcher_param_kind(self.module, generic, index));
            self.instructions.push(Instr::UnboxObject {
                dst: object.reg,
                value: args[index].reg,
                otherwise: scalar,
                span,
            });
            regs[index] = object.reg;
        }
        self.send_regs(generic, regs, dsts.clone(), span, site)?;
        self.instructions.push(Instr::Jump { label: join, span });
        self.instructions.push(Instr::Label { label: scalar });
        let results = self.emit_no_applicable_method(generic, &args, span)?;
        for (dst, result) in dsts.into_iter().zip(results) {
            self.instructions.push(Instr::Move {
                dst,
                src: result,
                span,
            });
        }
        self.instructions.push(Instr::Jump { label: join, span });
        self.instructions.push(Instr::Label { label: join });
        Ok(())
    }

    /// Sends `args`, already of the kinds the dispatcher takes.
    pub(super) fn send_regs(
        &mut self,
        generic: &sem::GenericFunction,
        args: Vec<Reg>,
        dsts: Vec<Reg>,
        span: Span,
        site: Option<sem::SiteId>,
    ) -> Result<(), LowerError> {
        // The method a send runs may be one the runtime selects or a
        // link's newest code, so the tape cannot see the shape of a
        // callable it returns: such a result opens as a slot's callable
        // does.
        for dst in &dsts {
            let index = (dst.0 as usize).wrapping_sub(1);
            if matches!(self.register_kinds.get(index), Some(ValueKind::Closure(_))) {
                self.callable_joins.push((*dst, false));
            }
        }
        if let Some(site) = site
            && let Some((method, callee)) = self.send_link(generic, site)
        {
            self.record(site, CheckCodegen::Linked);
            self.instructions.push(Instr::LinkedSend {
                dsts,
                method,
                callee,
                args,
                span,
            });
            return Ok(());
        }
        if let Some(positions) = self.guard_positions(generic) {
            let mut keys = Vec::with_capacity(positions.len());
            for &position in &positions {
                let key = self.alloc(ValueKind::U64);
                self.instructions.push(Instr::ClassOf {
                    dst: key.reg,
                    object: args[position],
                    input: dispatcher_param_kind(self.module, generic, position),
                    span,
                });
                keys.push(key.reg);
            }
            if let Some(site) = site {
                self.record(site, CheckCodegen::Guarded);
            }
            let guess = site.and_then(|site| self.send_guess(generic, &positions, site));
            self.instructions.push(Instr::GuardedSend {
                dsts,
                generic: generic.id,
                keys,
                args,
                guess,
                span,
            });
            return Ok(());
        }
        let callee = self.alloc(ValueKind::Function(None));
        self.instructions.push(Instr::SelectMethod {
            dst: callee.reg,
            generic: generic.id,
            args: args.clone(),
            span,
        });
        let arg_kinds = (0..generic.arity)
            .map(|index| dispatcher_param_kind(self.module, generic, index))
            .collect();
        let rets = self.value_kinds(&generic.result_kinds)?;
        self.instructions.push(Instr::CallIndirect {
            dsts,
            callee: callee.reg,
            args,
            arg_kinds,
            rets,
            span,
        });
        Ok(())
    }

    /// The positions a guarded send to `generic` keys on: those its dispatch
    /// plan selects by, when there are 1 to [`execution_tape::program::MAX_GUARD_KEYS`]
    /// and every argument there is a runtime object or a boxed `<object>`,
    /// whose class `obj.key` reads. `None` leaves the send to the runtime.
    pub(super) fn guard_positions(&self, generic: &sem::GenericFunction) -> Option<Vec<usize>> {
        let plan = self.ids.dispatch.get(generic.id.0 as usize)?.as_ref()?;
        let positions = &plan.positions;
        let keyable = (1..=execution_tape::program::MAX_GUARD_KEYS).contains(&positions.len())
            && positions.iter().all(|&position| {
                position < generic.arity
                    && matches!(
                        dispatcher_param_kind(self.module, generic, position),
                        ValueKind::Object(_) | ValueKind::Any
                    )
            });
        keyable.then(|| positions.clone())
    }

    /// The keys a guarded send at `site` expects, and the method they select:
    /// when typing found each keyed argument's declared type to be one class
    /// (exactly, or that class or a subclass), the dispatch plan selects a
    /// method for those classes, and calls it directly. Typing did not prove
    /// the classes, so this is only where the guard starts.
    pub(super) fn send_guess(
        &self,
        generic: &sem::GenericFunction,
        positions: &[usize],
        site: sem::SiteId,
    ) -> Option<(Vec<u64>, sem::MethodId)> {
        let decision = self.fact(site)?;
        if decision.actual.len() != generic.arity {
            return None;
        }
        let plan = self.ids.dispatch.get(generic.id.0 as usize)?.as_ref()?;
        let mut classes = vec![None; generic.arity];
        for &position in positions {
            let [atom] = decision.actual.get(position)?.atoms()? else {
                return None;
            };
            let class = match atom {
                interloko_model::types::Atom::Cone(class)
                | interloko_model::types::Atom::Exact(class) => *class,
                _ => return None,
            };
            classes[position] = Some(class);
        }
        let case = plan.select(
            |index| classes.get(index).copied().flatten(),
            |class, specializer| self.module.is_same_or_subclass(class, specializer),
        )?;
        if !case.direct {
            return None;
        }
        let keys = positions
            .iter()
            .map(|&position| classes[position].map(|class| u64::from(class.0)))
            .collect::<Option<Vec<_>>>()?;
        Some((keys, case.method))
    }

    /// The method a send to `generic` at `site` may call through its link,
    /// with that method's function: typing proved the dispatch, the
    /// argument classes are exact or, once their sealed cones are split, a
    /// few exact classes ([`typing::exact_class_tuples`]), the runtime table
    /// selects the same method typing did for each of them, and the method
    /// takes the send's arguments and results unchanged. The runtime layout, which every unit of a run shares, fixes
    /// which method those classes select, so the link need only follow the
    /// method's newest code.
    ///
    /// The call relies on the generic's contract alone, as a dynamic send
    /// does: the send's results keep the generic's kinds and types. A newer
    /// unit may replace the method, so nothing here trusts the method's
    /// narrower contract; the runtime repoints the link on install.
    pub(super) fn send_link(
        &self,
        generic: &sem::GenericFunction,
        site: sem::SiteId,
    ) -> Option<(sem::MethodId, FunctionId)> {
        let decision = self.fact(site)?;
        if decision.verdict != typing::TypingVerdict::Proved
            || decision.rule != typing::TypingRule::DispatchCovered
            || decision.actual.len() != generic.arity
        {
            return None;
        }
        let method = decision.selected_method?;
        let plan = self.ids.dispatch.get(generic.id.0 as usize)?.as_ref()?;
        // Every class the arguments may have, once sealed cones are split,
        // must select the method directly, as a request would.
        let (tuples, _) = typing::exact_class_tuples(self.module, &decision.actual)?;
        for exact in &tuples {
            let case = plan.select(
                |index| exact.get(index).copied(),
                |class, specializer| self.module.is_same_or_subclass(class, specializer),
            )?;
            if case.method != method || !case.direct {
                return None;
            }
        }
        let callee = *self.ids.methods.get(method.0 as usize)?;
        Some((method, callee))
    }

    pub(super) fn lower_dispatcher(
        &mut self,
        generic: &sem::GenericFunction,
    ) -> Result<(), LowerError> {
        for method in self.sorted_methods(generic) {
            if method.specializers.len() != generic.arity {
                return Err(invalid_semantic("method specializer arity is invalid"));
            }
            let class_const = self.alloc(ValueKind::U64);
            let cond = self.alloc(ValueKind::Bool);
            let method_rets = self.value_kinds(&method.result_kinds)?;
            let method_results = method_rets
                .iter()
                .copied()
                .map(|kind| self.alloc(kind))
                .collect::<Vec<_>>();
            let matched = self.alloc_label();
            let unmatched = self.alloc_label();

            for (index, specializer) in method.specializers.iter().copied().enumerate() {
                let Some(specializer) = specializer else {
                    continue;
                };
                let next_check = self.alloc_label();
                self.emit_specializer_match(
                    generic,
                    index,
                    specializer,
                    MatchScratch {
                        class_const: class_const.reg,
                        cond: cond.reg,
                    },
                    MatchLabels {
                        success: next_check,
                        failure: unmatched,
                    },
                    method.span,
                )?;
                self.instructions.push(Instr::Label { label: next_check });
            }
            self.instructions.push(Instr::Jump {
                label: matched,
                span: method.span,
            });
            self.instructions.push(Instr::Label { label: matched });
            let mut call_args = Vec::with_capacity(method.params.len());
            for (index, local_id) in method.params.iter().copied().enumerate() {
                let local = method
                    .locals
                    .get(local_id.0 as usize)
                    .ok_or_else(|| invalid_semantic("method parameter local id is out of range"))?;
                let value = Value {
                    reg: register_at(index),
                    kind: dispatcher_param_kind(self.module, generic, index),
                    reachable: true,
                };
                let value = self.coerce_value(value, self.value_kind(local.kind)?, method.span)?;
                call_args.push(value.reg);
            }
            self.instructions.push(Instr::Call {
                dsts: method_results.iter().map(|result| result.reg).collect(),
                callee: self
                    .ids
                    .methods
                    .get(method.id.0 as usize)
                    .copied()
                    .ok_or_else(|| invalid_semantic("method id is out of range"))?,
                args: call_args,
                span: method.span,
            });
            let generic_rets = self.value_kinds(&generic.result_kinds)?;
            if method_results.len() != generic_rets.len() {
                return Err(invalid_semantic(
                    "method return arity does not match generic signature",
                ));
            }
            let mut results = Vec::with_capacity(method_results.len());
            for (method_result, generic_ret) in method_results
                .iter()
                .copied()
                .zip(generic_rets.iter().copied())
            {
                results.push(
                    self.coerce_value(method_result, generic_ret, method.span)?
                        .reg,
                );
            }
            self.instructions.push(Instr::Return {
                values: results,
                span: method.span,
            });
            self.instructions.push(Instr::Label { label: unmatched });
        }

        self.signal_no_applicable_method(generic)
    }

    /// Ends `generic`'s dispatcher where no method matched its arguments:
    /// signals the `<no-applicable-method>` that names them, then returns
    /// what a `use-value` restart supplies instead, once each value passes
    /// the generic's declared result type. A class or class-object result
    /// is checked as an indirect entry checks a parameter, and a limited
    /// one for its range; a replacement that fails signals a `<type-error>`
    /// whose own replacement is checked again. A result sem knows to be a
    /// particular function or generic has that callable as its
    /// only value, which no check of a closure could establish, so the
    /// restart supplies no value for it and the dispatcher returns the
    /// callable itself. Other results are whatever their register kind
    /// holds, which the driver checks.
    pub(super) fn signal_no_applicable_method(
        &mut self,
        generic: &sem::GenericFunction,
    ) -> Result<(), LowerError> {
        let arguments = (0..generic.arity)
            .map(|index| Value {
                reg: register_at(index),
                kind: dispatcher_param_kind(self.module, generic, index),
                reachable: true,
            })
            .collect::<Vec<_>>();
        let values = self.emit_no_applicable_method(generic, &arguments, generic.span)?;
        self.instructions.push(Instr::Return {
            values,
            span: generic.span,
        });
        Ok(())
    }

    /// Signals the `<no-applicable-method>` of a send to `generic` with
    /// `arguments`, and returns the registers of the results that stand in
    /// for the send's, as [`Self::signal_no_applicable_method`] describes.
    pub(super) fn emit_no_applicable_method(
        &mut self,
        generic: &sem::GenericFunction,
        arguments: &[Value],
        span: Span,
    ) -> Result<Vec<Reg>, LowerError> {
        let vector_class = self
            .module
            .builtin_value_class(sem::BuiltinValueClass::Vector)
            .ok_or_else(|| invalid_semantic("module has no <vector> class"))?;
        let condition_class = self
            .module
            .condition_class(sem::ConditionClass::NoApplicableMethod)
            .ok_or_else(|| invalid_semantic("module has no <no-applicable-method> class"))?;
        let mut elements = Vec::with_capacity(arguments.len());
        for argument in arguments {
            elements.push(self.box_any(*argument, span)?.reg);
        }
        let arguments = self.alloc(ValueKind::Object(Some(vector_class)));
        self.instructions.push(Instr::VectorLiteral {
            dst: arguments.reg,
            elements,
            class: vector_class,
            span,
        });
        let condition = self.alloc(ValueKind::Object(Some(condition_class)));
        self.instructions.push(Instr::NoApplicableMethod {
            dst: condition.reg,
            generic: generic.id,
            arguments: arguments.reg,
            span,
        });
        // The results a replacement supplies: every one but a known
        // callable, whose only value is the callable. A callable comes as
        // the boxed `<object>` any callable boxes to, and is checked and
        // adapted to the result's signature below, as an argument crossing
        // a callable's boxed entry is.
        let mut results = Vec::with_capacity(generic.result_kinds.len());
        for kind in &generic.result_kinds {
            results.push(match kind {
                sem::ValueKind::KnownCallable(_) => None,
                sem::ValueKind::Callable => Some(self.alloc(BOXED_WIRE)),
                _ => Some(self.alloc(self.value_kind(*kind)?)),
            });
        }
        self.instructions.push(Instr::Signal {
            dsts: results.iter().flatten().map(|result| result.reg).collect(),
            condition: condition.reg,
            span,
        });
        for result in results.iter_mut().flatten() {
            *result = self.check_resumed_scalar(*result, span)?;
        }
        // Typing classifies none of a dispatcher's checks.
        let site = check_site_name(self.site_owner, None, span);
        let mut values = Vec::with_capacity(results.len());
        for (index, result) in results.iter().enumerate() {
            let Some(result) = result else {
                let sem::ValueKind::KnownCallable(callable) = generic.result_kinds[index] else {
                    return Err(invalid_semantic("generic result kind changed"));
                };
                values.push(self.lower_known_callable(callable, span)?.reg);
                continue;
            };
            if generic.result_kinds[index] == sem::ValueKind::Callable {
                let kind = self.value_kind_with_callable_signature(
                    sem::ValueKind::Callable,
                    generic
                        .result_callable_sigs
                        .get(index)
                        .cloned()
                        .flatten()
                        .as_ref(),
                )?;
                values.push(self.unwire(*result, kind, None, &site, span)?.reg);
                continue;
            }
            // A union result is a boxed `<object>`, checked against the
            // union as a declaration of it checks a value.
            if let sem::ValueKind::Union(union) = generic.result_kinds[index] {
                let union = self
                    .module
                    .union_type_object(union)
                    .cloned()
                    .ok_or_else(|| invalid_semantic("a generic's result names no union"))?;
                let type_error =
                    type_error_site(TypeErrorKind::Entry, union.clone(), site.clone(), span);
                values.push(self.check_union(*result, &union, type_error, span)?.reg);
                continue;
            }
            let target = match generic.result_ranges.get(index).copied().flatten() {
                Some(range) if result.kind == ValueKind::I64 => {
                    Some(sem::EntryTarget::Range(range))
                }
                _ => entry_target(result.kind),
            };
            let Some(target) = target else {
                values.push(result.reg);
                continue;
            };
            let checked = entry_check(
                &mut self.code(),
                target,
                result.reg,
                result.kind,
                site.clone(),
                span,
            );
            self.next_reg = register_at(self.register_kinds.len());
            values.push(checked);
        }
        Ok(values)
    }

    pub(super) fn emit_specializer_match(
        &mut self,
        generic: &sem::GenericFunction,
        index: usize,
        specializer: sem::ClassId,
        scratch: MatchScratch,
        labels: MatchLabels,
        span: Span,
    ) -> Result<(), LowerError> {
        if specializer == sem::OBJECT_CLASS_ID {
            self.instructions.push(Instr::Jump {
                label: labels.success,
                span,
            });
            return Ok(());
        }

        if let Some(scalar) = generic
            .param_kinds
            .get(index)
            .copied()
            .flatten()
            .filter(|kind| {
                kind.is_number()
                    || matches!(
                        kind,
                        sem::ValueKind::Bool
                            | sem::ValueKind::Char
                            | sem::ValueKind::Position
                            | sem::ValueKind::Callable
                            | sem::ValueKind::KnownCallable(_)
                    )
            })
        {
            let label = if is_scalar_value_class(self.module, value_kind(scalar)?, specializer) {
                labels.success
            } else {
                labels.failure
            };
            self.instructions.push(Instr::Jump { label, span });
            return Ok(());
        }

        let applicable = self
            .module
            .classes
            .iter()
            .filter(|class| self.module.is_same_or_subclass(class.id, specializer))
            .map(|class| class.id)
            .collect::<Vec<_>>();
        if applicable.is_empty() {
            self.instructions.push(Instr::Jump {
                label: labels.failure,
                span,
            });
            return Ok(());
        }

        let class_reg = self.alloc(ValueKind::U64);
        self.instructions.push(Instr::ClassOf {
            dst: class_reg.reg,
            object: register_at(index),
            input: dispatcher_param_kind(self.module, generic, index),
            span,
        });
        for class in applicable {
            let next = self.alloc_label();
            self.instructions.push(Instr::ConstU64 {
                dst: scratch.class_const,
                value: u64::from(class.0),
                span,
            });
            self.instructions.push(Instr::EqU64 {
                dst: scratch.cond,
                lhs: class_reg.reg,
                rhs: scratch.class_const,
                span,
            });
            self.instructions.push(Instr::Branch {
                cond: scratch.cond,
                then_label: labels.success,
                else_label: next,
                span,
            });
            self.instructions.push(Instr::Label { label: next });
        }
        self.instructions.push(Instr::Jump {
            label: labels.failure,
            span,
        });
        Ok(())
    }

    pub(super) fn sorted_methods(
        &self,
        generic: &sem::GenericFunction,
    ) -> Vec<&'module sem::Method> {
        sorted_methods(self.module, generic)
    }

    /// Calls a callable sem knows to be `generic`, such as `(area)(x)` or
    /// `g(x)` for a `g` bound to it: a send, as a call through the generic's value would
    /// make, but with the arguments as given, so a boxed `<object>` reaches
    /// dispatch (see [`Self::send`]) instead of a cast to the value's
    /// parameter kind. The callable is still evaluated, for its effects.
    pub(super) fn lower_known_generic_call(
        &mut self,
        callable: &sem::Expr,
        generic: sem::GenericFunctionId,
        args: &[sem::Expr],
        result_kinds: &[sem::ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let generic = self
            .module
            .generics
            .get(generic.0 as usize)
            .ok_or_else(|| invalid_semantic("generic id is out of range"))?;
        let _ = self.lower_expr(callable)?;
        let mut values = self.lower_generic_args(args, generic)?;
        // A send checks a limited parameter's range at its call site, which
        // sem inserts for a direct send; an applied one is checked here.
        for ((value, arg), range) in values.iter_mut().zip(args).zip(&generic.param_ranges) {
            if let Some(range) = *range
                && value.kind == ValueKind::I64
            {
                let type_error = self.type_error(
                    TypeErrorKind::Range,
                    range_expected(range),
                    None,
                    arg.span(),
                );
                *value = self.lower_range_check(*value, range, type_error, arg.span());
            }
        }
        let args = values;
        let results = self
            .value_kinds(&generic.result_kinds)?
            .into_iter()
            .map(|kind| self.alloc(kind))
            .collect::<Vec<_>>();
        self.send(
            generic,
            args,
            results.iter().map(|result| result.reg).collect(),
            span,
            None,
        )?;
        let kinds = self.value_kinds(result_kinds)?;
        if kinds.len() != results.len() {
            return Err(invalid_semantic(
                "applied generic result arity does not match its signature",
            ));
        }
        results
            .into_iter()
            .zip(kinds)
            .map(|(result, kind)| self.coerce_value(result, kind, span))
            .collect()
    }

    pub(super) fn lower_args_with_expected(
        &mut self,
        args: &[sem::Expr],
        expected: &[sem::ValueKind],
        expected_callable_sigs: &[Option<sem::CallableSignature>],
    ) -> Result<Vec<Reg>, LowerError> {
        let mut lowered = Vec::with_capacity(args.len());
        for (index, (arg, expected)) in args.iter().zip(expected).enumerate() {
            let value = self.lower_expr(arg)?;
            let expected = self.value_kind_with_callable_signature(
                *expected,
                expected_callable_sigs
                    .get(index)
                    .and_then(|signature| signature.as_ref()),
            )?;
            let value = self.coerce_value(value, expected, arg.span())?;
            lowered.push(value.reg);
        }
        Ok(lowered)
    }

    pub(super) fn lower_generic_args(
        &mut self,
        args: &[sem::Expr],
        generic: &sem::GenericFunction,
    ) -> Result<Vec<Value>, LowerError> {
        let mut lowered = Vec::with_capacity(args.len());
        for (index, arg) in args.iter().enumerate() {
            let value = self.lower_expr(arg)?;
            lowered.push(self.coerce_generic_arg(value, generic, index, arg.span())?);
        }
        Ok(lowered)
    }

    /// Converts argument `index` of a send to `generic` to the kind the
    /// send passes it at, except that a boxed `<object>` for a parameter
    /// the dispatcher takes as a runtime object stays boxed: [`Self::send`]
    /// unboxes it once every argument is evaluated.
    pub(super) fn coerce_generic_arg(
        &mut self,
        value: Value,
        generic: &sem::GenericFunction,
        index: usize,
        span: Span,
    ) -> Result<Value, LowerError> {
        let Some(expected) = generic.param_kinds.get(index) else {
            return Err(invalid_semantic(
                "generic call has more arguments than parameters",
            ));
        };
        let target = dispatcher_param_kind(self.module, generic, index);
        let dispatched = generic.dispatch_params.contains(&index);
        match *expected {
            Some(sem::ValueKind::Any) | None
                if value.kind == ValueKind::Any && matches!(target, ValueKind::Object(_)) =>
            {
                Ok(value)
            }
            Some(sem::ValueKind::Any) if dispatched => self.coerce_value(value, target, span),
            Some(expected) => {
                let expected = self.value_kind(expected)?;
                self.coerce_value(value, expected, span)
            }
            // Unannotated parameters keep their legacy pass-through for
            // non-object values unless the parameter carries boxed values.
            None if target == ValueKind::Any
                || (dispatched && matches!(value.kind, ValueKind::Object(_))) =>
            {
                self.coerce_value(value, target, span)
            }
            None => Ok(value),
        }
    }

    /// Lowers a send of a built-in collection generic to its kernel
    /// method's operation, run inline, when typing proved the send selects
    /// that method and every argument already has its parameter's kind;
    /// otherwise returns `None`, having emitted nothing.
    ///
    /// The generic is sealed over the classes its kernel methods specialize
    /// on ([`sem::GenericFunctionOrigin::admits_method`]), so no method a
    /// program or a later install adds can be more specific for these
    /// arguments, and inlining runs what dispatch would.
    pub(super) fn lower_kernel_collection_send(
        &mut self,
        generic: &sem::GenericFunction,
        args: &[sem::Expr],
        site: sem::SiteId,
        span: Span,
    ) -> Result<Option<Value>, LowerError> {
        if !matches!(
            generic.origin,
            sem::GenericFunctionOrigin::Collection { .. }
        ) {
            return Ok(None);
        }
        let Some(decision) = self.fact(site) else {
            return Ok(None);
        };
        if decision.verdict != typing::TypingVerdict::Proved
            || decision.rule != typing::TypingRule::DispatchCovered
        {
            return Ok(None);
        }
        let Some(method) = decision
            .selected_method
            .and_then(|method| self.module.methods.get(method.0 as usize))
        else {
            return Ok(None);
        };
        let sem::MethodOrigin::Collection { function } = method.origin else {
            return Ok(None);
        };
        let Some(row) = self.kernel_row(method, function) else {
            return Ok(None);
        };
        let Some(result_kind) = method.result_kinds.first() else {
            return Ok(None);
        };
        if method.generic != generic.id || method.params.len() != args.len() {
            return Ok(None);
        }
        for (param, arg) in method.params.iter().zip(args) {
            let Some(local) = method.locals.get(param.0 as usize) else {
                return Ok(None);
            };
            let actual = self.module.expr_kind(arg);
            // A subclass's instance fits too: a `<stretchy-vector>` runs
            // the `<vector>` method inline. Both are object registers.
            let subclass = matches!(
                (actual, local.kind),
                (
                    sem::ValueKind::Object(_) | sem::ValueKind::Vector(_),
                    sem::ValueKind::Object(_) | sem::ValueKind::Vector(_)
                )
            ) && self
                .module
                .value_kind_class(actual)
                .zip(self.module.value_kind_class(local.kind))
                .is_some_and(|(actual, expected)| {
                    self.module.is_same_or_subclass(actual, expected)
                });
            // An `<object>` parameter takes any value, which the operation
            // boxes.
            let fits = actual == local.kind
                || local.kind == sem::ValueKind::Any
                || subclass
                || (local.kind == sem::ValueKind::I64
                    && matches!(actual, sem::ValueKind::I32 | sem::ValueKind::U32));
            if !fits {
                return Ok(None);
            }
        }
        // The kernel method tests its keyword for `$unsupplied`; a call
        // whose keyword is known runs the operation that test would pick.
        let (required, keywords) = args.split_at(function.arity().min(args.len()));
        let result = match (keywords, row.with_default) {
            ([], _) => self.lower_intrinsic_call(row.operation, args, *result_kind, span)?,
            ([keyword], _) if keyword.is_unsupplied() => {
                self.lower_intrinsic_call(row.operation, required, *result_kind, span)?
            }
            // A default boxes to the `<object>` a vector's or a table's
            // defaulting operation takes; a string's takes a `<character>`,
            // which only the method's check establishes.
            ([_], Some(with_default)) if !matches!(with_default, sem::Intrinsic::Text(_)) => {
                self.lower_intrinsic_call(with_default, args, *result_kind, span)?
            }
            _ => return Ok(None),
        };
        self.record(site, CheckCodegen::Inlined);
        Ok(Some(result))
    }

    /// The row of [`sem::BUILTIN_METHODS`] the kernel method `method` of
    /// `function` runs: the one for its collection and key classes.
    pub(super) fn kernel_row(
        &self,
        method: &sem::Method,
        function: sem::CollectionFunction,
    ) -> Option<&'static sem::BuiltinMethod> {
        let key = method
            .specializers
            .get(function.collection_index() + 1)
            .copied()
            .flatten();
        sem::BUILTIN_METHODS.iter().find(|row| {
            row.function == function
                && self.module.builtin_value_class(row.collection) == Some(method.specializer)
                && match row.key {
                    Some(sem::MethodKey::Class(class)) => {
                        self.module.builtin_value_class(class) == key
                    }
                    Some(sem::MethodKey::Object) => key == Some(sem::OBJECT_CLASS_ID),
                    None => true,
                }
        })
    }
}

/// Returns the lowered kind of generic parameter `index` as dispatchers and
/// callers see it. `<object>` and unannotated dispatch parameters carry raw
/// object handles unless [`sem::Module::generic_param_boxes_scalars`] says
/// integers or floats may apply, in which case they carry boxed values.
pub(super) fn dispatcher_param_kind(
    module: &sem::Module,
    generic: &sem::GenericFunction,
    index: usize,
) -> ValueKind {
    let object_handle = generic.dispatch_params.contains(&index)
        && !module.generic_param_boxes_scalars(generic.id, index);
    match generic.param_kinds.get(index).copied().flatten() {
        Some(sem::ValueKind::Any) if object_handle => ValueKind::Object(None),
        Some(sem::ValueKind::Any | sem::ValueKind::Union(_)) => ValueKind::Any,
        Some(
            sem::ValueKind::Object(class)
            | sem::ValueKind::String(class)
            | sem::ValueKind::Symbol(class)
            | sem::ValueKind::Vector(class),
        ) => ValueKind::Object(Some(class)),
        Some(sem::ValueKind::I64) => ValueKind::I64,
        Some(sem::ValueKind::F64) => ValueKind::F64,
        Some(sem::ValueKind::I32) => ValueKind::I32,
        Some(sem::ValueKind::U32) => ValueKind::U32,
        Some(sem::ValueKind::F32) => ValueKind::F32,
        Some(sem::ValueKind::Bool) => ValueKind::Bool,
        Some(sem::ValueKind::Char) => ValueKind::Char,
        Some(sem::ValueKind::Position) => ValueKind::Position,
        Some(sem::ValueKind::Callable) => ValueKind::Closure(None),
        None if object_handle => ValueKind::Object(None),
        None => ValueKind::Any,
        Some(_) => ValueKind::Object(None),
    }
}

/// A generic's methods in the order its dispatcher tests them, most
/// specific first.
pub(super) fn sorted_methods<'module>(
    module: &'module sem::Module,
    generic: &sem::GenericFunction,
) -> Vec<&'module sem::Method> {
    let mut methods: Vec<_> = module
        .methods
        .iter()
        .filter(|method| method.generic == generic.id)
        .collect();
    methods.sort_by(|left, right| {
        if module.method_more_specific(left, right) {
            core::cmp::Ordering::Less
        } else if module.method_more_specific(right, left) {
            core::cmp::Ordering::Greater
        } else {
            left.id.0.cmp(&right.id.0)
        }
    });
    methods
}
