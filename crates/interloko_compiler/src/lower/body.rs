//! Function, method, closure, statement, local, and control-flow body lowering.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use execution_tape::program::Reg;

use crate::identity::DefinitionId;
use crate::sem;
use crate::syntax::Span;
use crate::typing;
use interloko_model::condition::{CONSTANT_CYCLE_CODE, ConstantCycleErrorSlot, TypeErrorKind};

use super::*;

impl<'module> BodyLowering<'module> {
    pub(super) fn for_function(
        module: &'module sem::Module,
        ids: &'module LowerIds,
        function: &'module sem::Function,
    ) -> Result<Self, LowerError> {
        let mut this = Self::new(module, ids, &function.locals);
        for (index, local_id) in function.params.iter().copied().enumerate() {
            let reg = register_at(index);
            this.bind_param(function.locals.get(local_id.0 as usize), local_id, reg)?;
        }
        this.next_reg = register_at(function.params.len());
        Ok(this)
    }

    pub(super) fn for_method(
        module: &'module sem::Module,
        ids: &'module LowerIds,
        method: &'module sem::Method,
    ) -> Result<Self, LowerError> {
        let mut this = Self::new(module, ids, &method.locals);
        for (index, local_id) in method.params.iter().copied().enumerate() {
            let reg = register_at(index);
            this.bind_param(method.locals.get(local_id.0 as usize), local_id, reg)?;
        }
        this.next_reg = register_at(method.params.len());
        Ok(this)
    }

    pub(super) fn for_closure(
        module: &'module sem::Module,
        ids: &'module LowerIds,
        closure: &'module sem::Closure,
    ) -> Result<Self, LowerError> {
        let mut this = Self::new(module, ids, &closure.locals);
        let env = Value {
            reg: register_at(0),
            kind: ValueKind::Aggregate,
            reachable: true,
        };
        this.register_kinds.push(ValueKind::Aggregate);
        this.env = Some(env);
        this.captures = &closure.captures;
        this.closure = Some(closure.id);
        this.params.push(Param {
            source: None,
            name: "$env".into(),
            kind: ValueKind::Aggregate,
            reg: env.reg,
        });
        for (index, local_id) in closure.params.iter().copied().enumerate() {
            let reg = register_at(index + 1);
            this.bind_param(closure.locals.get(local_id.0 as usize), local_id, reg)?;
        }
        this.next_reg = register_at(closure.params.len() + 1);
        Ok(this)
    }

    /// Lets this body act on `facts` about the sites `owner` decides.
    pub(super) const fn typed(
        mut self,
        facts: &'module TypingFacts<'module>,
        owner: Option<DefinitionId>,
    ) -> Self {
        self.facts = Some(facts);
        self.owner = owner;
        self.site_owner = owner;
        self
    }

    pub(super) fn bind_param(
        &mut self,
        local: Option<&sem::Local>,
        local_id: sem::LocalId,
        reg: Reg,
    ) -> Result<(), LowerError> {
        let Some(local) = local else {
            return Err(invalid_semantic("parameter local id is out of range"));
        };
        let kind =
            self.value_kind_with_callable_signature(local.kind, local.callable_signature.as_ref())?;
        let value = Value {
            reg,
            kind,
            reachable: true,
        };
        self.set_local(local_id, value)?;
        assert_eq!(register_at(self.register_kinds.len()), reg);
        self.register_kinds.push(kind);
        if matches!(kind, ValueKind::Closure(_)) {
            self.proven_callables.push(reg);
        }
        self.params.push(Param {
            source: Some(local_id),
            name: local.name.clone(),
            kind,
            reg,
        });
        self.locals.push(Local {
            source: local_id,
            name: local.name.clone(),
            kind,
            reg,
        });
        Ok(())
    }

    pub(super) fn lower_block(
        &mut self,
        block: &sem::Block,
        expected: &[ValueKind],
    ) -> Result<(), LowerError> {
        self.direct_reads = reads::direct_reads(block);
        self.lower_statements(&block.statements)?;
        let results = self.lower_results_expr(&block.result)?;
        if results.len() != expected.len() {
            return Err(invalid_semantic(
                "return arity does not match function signature",
            ));
        }
        let mut values = Vec::with_capacity(results.len());
        for (result, expected) in results.into_iter().zip(expected.iter().copied()) {
            values.push(
                self.coerce_value(result, expected, block.result.span())?
                    .reg,
            );
        }
        self.instructions.push(Instr::Return {
            values,
            span: block.result.span(),
        });
        Ok(())
    }

    /// Opens a protected region catching `catches`, starting it at a block
    /// of its own.
    ///
    /// The tape keeps a register's facts (such as the known shape of a
    /// callable value) along an exceptional edge only when the block that
    /// raises does not write the register, since it cannot tell whether a
    /// write in that block came before the raise. A region that began in
    /// the middle of a block would share that block with code before it, so
    /// a callable made just before a `handle` or `block` would lose its
    /// shape on the way to the handler and could not be called after it.
    pub(super) fn enter_region(&mut self, catches: Vec<Catch>, span: Span) {
        let start = self.alloc_label();
        self.instructions.push(Instr::Jump { label: start, span });
        self.instructions.push(Instr::Label { label: start });
        self.instructions.push(Instr::EnterRegion { catches });
    }

    /// Moves each parameter that is assigned out of its input register, on
    /// entry: into a register of its own ([`Self::home`]), or into a cell
    /// when a closure shares it. The input registers then keep the
    /// arguments as passed, which a retry region calls the newer code with,
    /// and an assignment changes only the parameter.
    pub(super) fn home_params(
        &mut self,
        params: &[sem::LocalId],
        span: Span,
    ) -> Result<(), LowerError> {
        for param in params.iter().copied() {
            let Some(value) = self.local_regs.get(param.0 as usize).copied().flatten() else {
                return Err(invalid_semantic("parameter is not bound"));
            };
            let homed = self.home(param, value, span);
            self.set_local(param, homed)?;
            // The frame's local now lives where it was homed, as a `let`'s
            // does; the input register keeps the argument for a retry.
            if let Some(local) = self.locals.iter_mut().find(|local| local.source == param) {
                local.kind = homed.kind;
                local.reg = homed.reg;
            }
        }
        Ok(())
    }

    /// Lowers a function or method body inside a retry region.
    ///
    /// A retry exception counts down through the retry regions it crosses.
    /// The region it reaches at zero calls the function it carries with this
    /// frame's own arguments and returns the results, so the frame's caller
    /// sees an ordinary return from the newer code. The input registers
    /// hold the arguments as passed: the body never writes them, and an
    /// assigned parameter moves out of its on entry ([`Self::home_params`]).
    pub(super) fn lower_retryable_block(
        &mut self,
        block: &sem::Block,
        expected: &[ValueKind],
        span: Span,
    ) -> Result<(), LowerError> {
        let retry_label = self.alloc_label();
        self.instructions.push(Instr::EnterRegion {
            catches: vec![Catch::Tag {
                tag: ControlTag::Retry,
                target: retry_label,
            }],
        });
        self.lower_block(block, expected)?;
        self.instructions.push(Instr::LeaveRegion);

        let remaining = self.alloc(ValueKind::I64);
        let callee = self.alloc(ValueKind::Function(None));
        let exception = self.alloc(ValueKind::Exn);
        self.instructions.push(Instr::CatchTarget {
            label: retry_label,
            params: vec![remaining.reg, callee.reg, exception.reg],
        });
        let zero = self.alloc(ValueKind::I64);
        let here = self.alloc(ValueKind::Bool);
        let here_label = self.alloc_label();
        let onward_label = self.alloc_label();
        self.instructions.push(Instr::ConstI64 {
            dst: zero.reg,
            value: 0,
            span,
        });
        self.instructions.push(Instr::I64Compare {
            dst: here.reg,
            op: sem::CompareOp::Eq,
            lhs: remaining.reg,
            rhs: zero.reg,
            span,
        });
        self.instructions.push(Instr::Branch {
            cond: here.reg,
            then_label: here_label,
            else_label: onward_label,
            span,
        });

        self.instructions.push(Instr::Label {
            label: onward_label,
        });
        let one = self.alloc(ValueKind::I64);
        let next = self.alloc(ValueKind::I64);
        let overflow = self.alloc(ValueKind::Bool);
        self.instructions.push(Instr::ConstI64 {
            dst: one.reg,
            value: 1,
            span,
        });
        self.instructions.push(Instr::I64Binary {
            dst: next.reg,
            overflow: overflow.reg,
            op: I64ArithOp::Sub,
            lhs: remaining.reg,
            rhs: one.reg,
            span,
        });
        self.instructions.push(Instr::Throw {
            tag: ControlTag::Retry,
            payload: vec![next.reg, callee.reg],
            span,
        });

        self.instructions.push(Instr::Label { label: here_label });
        let args = self.params.iter().map(|param| param.reg).collect();
        let arg_kinds = self.params.iter().map(|param| param.kind).collect();
        let results = expected
            .iter()
            .map(|kind| self.alloc(*kind).reg)
            .collect::<Vec<_>>();
        self.instructions.push(Instr::CallIndirect {
            dsts: results.clone(),
            callee: callee.reg,
            args,
            arg_kinds,
            rets: expected.to_vec(),
            span,
        });
        self.instructions.push(Instr::Return {
            values: results,
            span,
        });
        Ok(())
    }

    /// Lowers a body's statements: binds each `let`'s locals, and evaluates
    /// each expression statement for effect.
    pub(super) fn lower_statements(
        &mut self,
        statements: &[sem::Statement],
    ) -> Result<(), LowerError> {
        for statement in statements {
            let let_binding = match statement {
                sem::Statement::Let(let_binding) => let_binding,
                sem::Statement::Expr(expr) => {
                    let _ = self.lower_results_expr(expr)?;
                    continue;
                }
            };
            if self.binds_recursively(let_binding) {
                self.lower_letrec(let_binding)?;
                continue;
            }
            if let [local] = let_binding.locals.as_slice() {
                let (local_name, local_kind) = {
                    let local_info = self
                        .current_local(*local)
                        .ok_or_else(|| invalid_semantic("local id is out of range"))?;
                    (local_info.name.clone(), local_info.kind)
                };
                let value = self.lower_expr(&let_binding.value)?;
                let callable_signature = self
                    .current_local(*local)
                    .and_then(|local| local.callable_signature.as_ref());
                let expected =
                    self.value_kind_with_callable_signature(local_kind, callable_signature)?;
                let value = self.coerce_value(value, expected, let_binding.span)?;
                let value = self.home(*local, value, let_binding.span);
                self.set_local(*local, value)?;
                self.locals.push(Local {
                    source: *local,
                    name: local_name,
                    kind: value.kind,
                    reg: value.reg,
                });
                continue;
            }

            let values = self.lower_results_expr(&let_binding.value)?;
            for (local, value) in let_binding.locals.iter().copied().zip(values) {
                let (local_name, local_kind) = {
                    let local_info = self
                        .current_local(local)
                        .ok_or_else(|| invalid_semantic("local id is out of range"))?;
                    (local_info.name.clone(), local_info.kind)
                };
                let callable_signature = self
                    .current_local(local)
                    .and_then(|local| local.callable_signature.as_ref());
                let expected =
                    self.value_kind_with_callable_signature(local_kind, callable_signature)?;
                let value = self.coerce_value(value, expected, let_binding.span)?;
                let value = self.home(local, value, let_binding.span);
                self.set_local(local, value)?;
                self.locals.push(Local {
                    source: local,
                    name: local_name,
                    kind: value.kind,
                    reg: value.reg,
                });
            }
        }
        Ok(())
    }

    /// Whether `binding` is a `letrec`, a local method group's: its value's
    /// closures capture the shared locals it binds, whose cells must exist
    /// before the closures are made.
    pub(super) fn binds_recursively(&self, binding: &sem::Let) -> bool {
        let closures = match &binding.value {
            sem::Expr::Values { values, .. } => values.as_slice(),
            value => core::slice::from_ref(value),
        };
        closures.iter().any(|closure| match closure {
            sem::Expr::Closure { captures, .. } => captures
                .iter()
                .any(|capture| capture.shared && binding.locals.contains(&capture.source)),
            _ => false,
        })
    }

    /// Lowers a `letrec` ([`Self::binds_recursively`]): makes the cell of
    /// each shared local it binds, holding a placeholder nothing reads,
    /// then the closures, which capture the cells, then stores each closure
    /// in its local.
    pub(super) fn lower_letrec(&mut self, binding: &sem::Let) -> Result<(), LowerError> {
        let span = binding.span;
        for local in &binding.locals {
            let (name, shared) = self
                .current_local(*local)
                .map(|local| (local.name.clone(), local.shared))
                .ok_or_else(|| invalid_semantic("local id is out of range"))?;
            if !shared {
                continue;
            }
            let placeholder = self.alloc(ValueKind::Bool);
            let cell = self.alloc(ValueKind::Object(None));
            self.instructions.extend([
                Instr::ConstBool {
                    dst: placeholder.reg,
                    value: false,
                    span,
                },
                Instr::CellNew {
                    dst: cell.reg,
                    value: placeholder.reg,
                    kind: ValueKind::Bool,
                    span,
                },
            ]);
            self.set_local(*local, cell)?;
            self.locals.push(Local {
                source: *local,
                name,
                kind: cell.kind,
                reg: cell.reg,
            });
        }
        let values = self.lower_results_expr(&binding.value)?;
        for (local, value) in binding.locals.iter().copied().zip(values) {
            let (name, kind, shared) = self
                .current_local(local)
                .map(|info| (info.name.clone(), info.kind, info.shared))
                .ok_or_else(|| invalid_semantic("local id is out of range"))?;
            let signature = self
                .current_local(local)
                .and_then(|local| local.callable_signature.as_ref());
            let expected = self.value_kind_with_callable_signature(kind, signature)?;
            let value = self.coerce_value(value, expected, span)?;
            if shared {
                let cell = self
                    .local_regs
                    .get(local.0 as usize)
                    .copied()
                    .flatten()
                    .ok_or_else(|| invalid_semantic("a letrec local has no cell"))?;
                self.instructions.push(Instr::CellSet {
                    cell: cell.reg,
                    value: value.reg,
                    kind: value.kind,
                    span,
                });
                continue;
            }
            let value = self.home(local, value, span);
            self.set_local(local, value)?;
            self.locals.push(Local {
                source: local,
                name,
                kind: value.kind,
                reg: value.reg,
            });
        }
        Ok(())
    }

    /// The register `local` lives in, bound to `value`.
    ///
    /// A local is otherwise the register of the value bound to it, which
    /// other locals and pending operands may share. An assigned local gets
    /// a register of its own that only its binding and assignments write,
    /// so an assignment changes nothing but the local, and a read that an
    /// assignment may overtake copies it ([`Self::read_local`]). A local
    /// bound to an assigned local's register gets a copy too. The tape does
    /// not know the shape of a callable value in an assigned local's
    /// register: assignments may store any of them.
    pub(super) fn home(&mut self, local: sem::LocalId, value: Value, span: Span) -> Value {
        if self.current_local(local).is_some_and(|local| local.shared) {
            let cell = self.alloc(ValueKind::Object(None));
            self.instructions.push(Instr::CellNew {
                dst: cell.reg,
                value: value.reg,
                kind: value.kind,
                span,
            });
            return Value {
                reachable: value.reachable,
                ..cell
            };
        }
        let assigned = self
            .current_local(local)
            .is_some_and(|local| local.assigned);
        if !assigned && !self.is_assigned_register(value.reg) {
            return value;
        }
        let home = self.alloc(value.kind);
        if matches!(value.kind, ValueKind::Closure(_)) {
            self.callable_joins.push((home.reg, false));
        }
        self.instructions.push(Instr::Move {
            dst: home.reg,
            src: value.reg,
            span,
        });
        Value {
            reachable: value.reachable,
            ..home
        }
    }

    /// Whether `reg` is an assigned local's register.
    pub(super) fn is_assigned_register(&self, reg: Reg) -> bool {
        self.source_locals
            .iter()
            .zip(&self.local_regs)
            .any(|(local, value)| {
                local.assigned && !local.shared && value.is_some_and(|value| value.reg == reg)
            })
    }

    /// Reads the value the cell in `cell` holds, of category `kind`.
    pub(super) fn cell_get(&mut self, cell: Reg, kind: ValueKind, span: Span) -> Value {
        let value = self.alloc(kind);
        self.instructions.push(Instr::CellGet {
            dst: value.reg,
            cell,
            kind,
            span,
        });
        if matches!(kind, ValueKind::Closure(_)) {
            // Any callable of the local's type may have been stored.
            self.callable_joins.push((value.reg, false));
        }
        value
    }

    /// The value of `local` at the read `expr`: its register, or for an
    /// assigned local whose register an assignment may change before the
    /// read is used, a copy of its register taken now ([`reads`]).
    pub(super) fn read_local(
        &mut self,
        expr: &sem::Expr,
        local: sem::LocalId,
        span: Span,
    ) -> Result<Value, LowerError> {
        let value = self
            .local_regs
            .get(local.0 as usize)
            .and_then(|value| *value)
            .ok_or_else(|| invalid_semantic("local was read before assignment"))?;
        if let Some(local) = self.current_local(local).filter(|local| local.shared) {
            let kind = self.value_kind_with_callable_signature(
                local.kind,
                local.callable_signature.as_ref(),
            )?;
            return Ok(self.cell_get(value.reg, kind, span));
        }
        let direct = self
            .direct_reads
            .iter()
            .any(|read| core::ptr::eq(*read, expr));
        if direct
            || !self
                .current_local(local)
                .is_some_and(|local| local.assigned)
        {
            return Ok(value);
        }
        let copy = self.alloc(value.kind);
        self.note_callable_move(copy.reg, value.reg);
        self.instructions.push(Instr::Move {
            dst: copy.reg,
            src: value.reg,
            span,
        });
        Ok(copy)
    }

    /// The cell a closure's capture of a shared local holds.
    pub(super) fn capture_cell(&mut self, env: Value, capture: sem::CaptureId, span: Span) -> Reg {
        let cell = self.alloc(ValueKind::Object(None));
        self.instructions.push(Instr::CaptureGet {
            dst: cell.reg,
            env: env.reg,
            index: capture.0 as usize,
            kind: ValueKind::Object(None),
            span,
        });
        cell.reg
    }

    /// Lowers `name := value` through a closure's capture of a shared
    /// local: the value, converted to the local's kind, goes into the cell
    /// the capture holds, and is the result.
    pub(super) fn lower_assign_capture(
        &mut self,
        capture: sem::CaptureId,
        kind: sem::ValueKind,
        callable_signature: Option<&sem::CallableSignature>,
        value: &sem::Expr,
        span: Span,
    ) -> Result<Value, LowerError> {
        let expected = self.value_kind_with_callable_signature(kind, callable_signature)?;
        let value = self.lower_expr(value)?;
        let value = self.coerce_value(value, expected, span)?;
        let env = self
            .env
            .ok_or_else(|| invalid_semantic("capture assigned outside closure body"))?;
        if !self
            .captures
            .get(capture.0 as usize)
            .is_some_and(|capture| capture.shared)
        {
            return Err(invalid_semantic("assigned capture is not shared"));
        }
        let cell = self.capture_cell(env, capture, span);
        self.instructions.push(Instr::CellSet {
            cell,
            value: value.reg,
            kind: value.kind,
            span,
        });
        Ok(value)
    }

    /// Lowers `local := value`: the value, converted to the local's kind,
    /// moves into the local's register ([`Self::home`]) and is the result.
    pub(super) fn lower_assign_local(
        &mut self,
        local: sem::LocalId,
        kind: sem::ValueKind,
        callable_signature: Option<&sem::CallableSignature>,
        value: &sem::Expr,
        span: Span,
    ) -> Result<Value, LowerError> {
        let expected = self.value_kind_with_callable_signature(kind, callable_signature)?;
        let value = self.lower_expr(value)?;
        let mut value = self.coerce_value(value, expected, span)?;
        let home = self
            .local_regs
            .get(local.0 as usize)
            .and_then(|value| *value)
            .ok_or_else(|| invalid_semantic("local was assigned before its binding"))?;
        // A callable of a known signature, such as a named function, goes
        // into a local of the plain kind as it is: the register is the same,
        // and the local promises only its own kind.
        if matches!(
            (value.kind, home.kind),
            (ValueKind::Function(Some(_)), ValueKind::Function(None))
                | (ValueKind::Closure(Some(_)), ValueKind::Closure(None))
        ) {
            value.kind = home.kind;
        }
        if self.current_local(local).is_some_and(|local| local.shared) {
            self.instructions.push(Instr::CellSet {
                cell: home.reg,
                value: value.reg,
                kind: value.kind,
                span,
            });
            return Ok(value);
        }
        if home.kind != value.kind
            || self
                .unboxed_locals
                .iter()
                .any(|(unboxed, _)| *unboxed == home.reg)
        {
            return Err(invalid_semantic(
                "assigned local has no register of its own",
            ));
        }
        self.note_callable_move(home.reg, value.reg);
        self.instructions.push(Instr::Move {
            dst: home.reg,
            src: value.reg,
            span,
        });
        Ok(value)
    }

    /// Lowers `while (test) body end` or `until (test) body end` to a loop
    /// of tape jumps: the head evaluates the test and branches to the body
    /// or past the loop, and the body jumps back to the head. A loop
    /// produces no values.
    pub(super) fn lower_loop(
        &mut self,
        kind: sem::LoopKind,
        test: &sem::Expr,
        body: &sem::Block,
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let head = self.alloc_label();
        let iteration = self.alloc_label();
        let exit = self.alloc_label();
        self.instructions.push(Instr::Jump { label: head, span });
        self.instructions.push(Instr::Label { label: head });
        let test = self.lower_expr(test)?;
        if test.kind != ValueKind::Bool {
            return Err(invalid_semantic("loop test is not bool"));
        }
        let (then_label, else_label) = if kind.continues_on() {
            (iteration, exit)
        } else {
            (exit, iteration)
        };
        self.instructions.push(Instr::Branch {
            cond: test.reg,
            then_label,
            else_label,
            span,
        });
        self.instructions.push(Instr::Label { label: iteration });
        self.lower_statements(&body.statements)?;
        let values = self.lower_results_expr(&body.result)?;
        if values.iter().all(|value| value.reachable) {
            self.instructions.push(Instr::Jump { label: head, span });
        }
        self.instructions.push(Instr::Label { label: exit });
        Ok(Vec::new())
    }

    /// Lowers a `block` expression whose results have the semantic kinds
    /// `result_kinds`: the join of the body's results and the exit's.
    ///
    /// Without an exit or cleanup the body is lowered inline. Otherwise the
    /// body runs in a region. An exit pushes an exit point, binds a closure
    /// over its token, and catches its signature's exit tag: a payload with
    /// this activation's token becomes the block's values, any other exit
    /// continues outward. A catch-all clause handles every other exception.
    /// Each abnormal path pops the exit point, runs the cleanup and only then
    /// continues; the normal exit does the same inline. Cleanup code is
    /// therefore emitted once per path, and an exception it raises replaces
    /// the one in flight.
    pub(super) fn lower_block_expr_results(
        &mut self,
        result_kinds: &[sem::ValueKind],
        exit: Option<&sem::BlockExit>,
        body: &sem::Block,
        cleanup: Option<&sem::Block>,
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        if exit.is_none() && cleanup.is_none() {
            self.lower_statements(&body.statements)?;
            return self.lower_results_expr(&body.result);
        }
        // Values leaving through the exit arrive with the exit's own kinds.
        let exit_kinds = exit
            .map(|exit| self.value_kinds(&exit.result_kinds))
            .transpose()?
            .unwrap_or_default();
        let exit_local = exit.map(|exit| exit.local);
        let exit = exit.map(|exit| self.bind_exit(exit, span)).transpose()?;
        let unwind_label = self.alloc_label();
        let exit_label = self.alloc_label();
        let join_label = self.alloc_label();
        let mut catches = Vec::with_capacity(2);
        if let Some(exit) = &exit {
            catches.push(Catch::Tag {
                tag: ControlTag::Exit(exit.signature),
                target: exit_label,
            });
        }
        catches.push(Catch::All {
            target: unwind_label,
        });
        self.enter_region(catches, span);
        if let (Some(sem_exit), Some(bound)) = (exit_local, exit) {
            self.exits.push((sem_exit, bound));
        }
        self.lower_statements(&body.statements)?;
        let body_values = self.lower_results_expr(&body.result);
        if exit_local.is_some() {
            self.exits.pop();
        }
        let body_values = body_values?;
        self.instructions.push(Instr::LeaveRegion);
        let results = self
            .value_kinds(result_kinds)?
            .into_iter()
            .map(|kind| self.alloc(kind))
            .collect::<Vec<_>>();
        if body_values.len() != results.len() {
            return Err(invalid_semantic(
                "block body arity does not match its result",
            ));
        }

        // The body's values move to the block's results before the cleanup
        // runs: a value may be a local's register, which the cleanup may
        // assign.
        let mut reachable = body_values.iter().all(|value| value.reachable);
        if reachable {
            self.move_results(&results, &body_values, body.result.span())?;
            reachable = self.leave_block(exit.as_ref(), cleanup, span)?;
        }
        if reachable {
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
        if self.leave_block(exit.as_ref(), cleanup, span)? {
            self.instructions.push(Instr::Rethrow {
                exception: unwound.reg,
                span,
            });
        }

        if let Some(exit) = &exit {
            let target = self.alloc(ValueKind::U64);
            let exited = exit_kinds
                .iter()
                .map(|kind| self.alloc(*kind))
                .collect::<Vec<_>>();
            let thrown = self.alloc(ValueKind::Exn);
            let mut params = vec![target.reg];
            params.extend(exited.iter().map(|value| value.reg));
            params.push(thrown.reg);
            self.instructions.push(Instr::CatchTarget {
                label: exit_label,
                params,
            });
            if self.leave_block(Some(exit), cleanup, span)? {
                let mine = self.alloc(ValueKind::Bool);
                let mine_label = self.alloc_label();
                let onward_label = self.alloc_label();
                self.instructions.push(Instr::EqU64 {
                    dst: mine.reg,
                    lhs: target.reg,
                    rhs: exit.token.reg,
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
                    exception: thrown.reg,
                    span,
                });
                self.instructions.push(Instr::Label { label: mine_label });
                self.move_results(&results, &exited, span)?;
                self.instructions.push(Instr::Jump {
                    label: join_label,
                    span,
                });
                reachable = true;
            }
        }

        self.instructions.push(Instr::Label { label: join_label });
        Ok(results
            .into_iter()
            .map(|result| Value {
                reachable,
                ..result
            })
            .collect())
    }

    /// Pushes an exit point and binds the block's exit local to a closure
    /// over its token.
    pub(super) fn bind_exit(
        &mut self,
        exit: &sem::BlockExit,
        span: Span,
    ) -> Result<BoundExit, LowerError> {
        let thunk = self
            .ids
            .exit_thunks
            .iter()
            .find(|thunk| thunk.kinds == exit.result_kinds)
            .ok_or_else(|| invalid_semantic("block exit signature has no thunk"))?;
        let (signature, function, boxed) = (thunk.signature, thunk.function, thunk.boxed);
        let token = self.alloc(ValueKind::U64);
        self.instructions.push(Instr::PushExit {
            dst: token.reg,
            span,
        });
        let procedure = self.emit_callable_new(
            function,
            BoxedEntry::Function(boxed),
            signature,
            &[token.reg],
            span,
        )?;
        self.set_local(exit.local, procedure)?;
        let local = self
            .current_local(exit.local)
            .ok_or_else(|| invalid_semantic("block exit local id is out of range"))?;
        self.locals.push(Local {
            source: exit.local,
            name: local.name.clone(),
            kind: procedure.kind,
            reg: procedure.reg,
        });
        Ok(BoundExit { token, signature })
    }

    /// Ends a block's extent on one path: pops its exit point, then runs its
    /// cleanup. Returns whether control continues afterwards.
    pub(super) fn leave_block(
        &mut self,
        exit: Option<&BoundExit>,
        cleanup: Option<&sem::Block>,
        span: Span,
    ) -> Result<bool, LowerError> {
        if let Some(exit) = exit {
            self.instructions.push(Instr::PopBinding {
                token: exit.token.reg,
                span,
            });
        }
        match cleanup {
            Some(cleanup) => self.lower_cleanup(cleanup),
            None => Ok(true),
        }
    }

    /// Moves one arm's values into the result registers of a join (an `if`,
    /// a `handle`, a `block`), converting each to the join's kind: an arm may
    /// produce a narrower kind than the join semantic analysis gave it.
    pub(super) fn move_results(
        &mut self,
        results: &[Value],
        values: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        for (result, value) in results.iter().zip(values) {
            let value = self.coerce_value(*value, result.kind, span)?;
            self.note_callable_move(result.reg, value.reg);
            self.instructions.push(Instr::Move {
                dst: result.reg,
                src: value.reg,
                span,
            });
        }
        Ok(())
    }

    /// Records that a join moves `src` into `dst`, for
    /// [`Self::callable_shape_known`].
    pub(super) fn note_callable_move(&mut self, dst: Reg, src: Reg) {
        let index = (dst.0 as usize).wrapping_sub(1);
        if !matches!(self.register_kinds.get(index), Some(ValueKind::Closure(_))) {
            return;
        }
        let known = self.callable_shape_known(src);
        match self
            .callable_joins
            .iter_mut()
            .find(|(join, _)| *join == dst)
        {
            Some((_, all)) => *all &= known,
            None => self.callable_joins.push((dst, known)),
        }
    }

    /// Whether the tape knows the shape of the callable value in `reg`: a
    /// parameter, a capture, a new callable value or a call's result, whose
    /// contract proves it, or a join of only such values. Any other, such
    /// as a slot's value, opens through [`FunctionKind::CallableParts`].
    ///
    /// The tape keeps what an instruction proves only within a straight
    /// run of code, so a value an instruction made counts only until code
    /// that may branch, such as a check ([`keeps_projections`]); a
    /// parameter's contract holds throughout.
    pub(super) fn callable_shape_known(&self, reg: Reg) -> bool {
        if let Some((_, known)) = self.callable_joins.iter().find(|(join, _)| *join == reg) {
            return *known;
        }
        if self.params.iter().any(|param| param.reg == reg) {
            return self.proven_callables.contains(&reg);
        }
        // A send's callable results are joins of unknown shape, recorded
        // when the send is lowered, so only calls prove a result here.
        let defined = self.instructions.iter().rposition(|instr| match instr {
            Instr::Call { dsts, .. } | Instr::CallIndirect { dsts, .. } => dsts.contains(&reg),
            Instr::CallableNew { dst, .. } | Instr::Move { dst, .. } => *dst == reg,
            _ => false,
        });
        let Some(defined) = defined else {
            return self.proven_callables.contains(&reg);
        };
        // A `Move` redefines the register with whatever it moves, which a
        // join records ([`Self::note_callable_move`]); any other move proves
        // nothing, whatever the register held before.
        let proven = match self.instructions[defined] {
            Instr::Move { .. } => false,
            Instr::Call { .. } | Instr::CallIndirect { .. } => true,
            _ => self.proven_callables.contains(&reg),
        };
        proven && self.instructions[defined..].iter().all(keeps_projections)
    }

    /// Lowers a cleanup body for effect, returning whether control can
    /// continue after it.
    pub(super) fn lower_cleanup(&mut self, cleanup: &sem::Block) -> Result<bool, LowerError> {
        self.lower_statements(&cleanup.statements)?;
        let values = self.lower_results_expr(&cleanup.result)?;
        Ok(values.iter().all(|value| value.reachable))
    }

    pub(super) fn lower_expr(&mut self, expr: &sem::Expr) -> Result<Value, LowerError> {
        match expr {
            sem::Expr::ConstI64 { value, span } => {
                let result = self.alloc(ValueKind::I64);
                self.instructions.push(Instr::ConstI64 {
                    dst: result.reg,
                    value: *value,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::ConstF64 { value, span } => {
                let result = self.alloc(ValueKind::F64);
                self.instructions.push(Instr::ConstF64 {
                    dst: result.reg,
                    value: *value,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::Const32 { value, span } => {
                let result = self.alloc(match value {
                    sem::Number32::I32(_) => ValueKind::I32,
                    sem::Number32::U32(_) => ValueKind::U32,
                    sem::Number32::F32(_) => ValueKind::F32,
                });
                self.instructions.push(Instr::Const32 {
                    dst: result.reg,
                    value: *value,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::ConstBool { value, span } => {
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::ConstBool {
                    dst: result.reg,
                    value: *value,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::ConstChar { value, span } => {
                // A character's register is a `u32`'s.
                let result = self.alloc(ValueKind::Char);
                self.instructions.push(Instr::Const32 {
                    dst: result.reg,
                    value: sem::Number32::U32(u32::from(*value)),
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::StringLiteral { value, class, span } => {
                let result = self.alloc(ValueKind::Object(Some(*class)));
                self.instructions.push(Instr::StringLiteral {
                    dst: result.reg,
                    value: value.clone(),
                    class: *class,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::SymbolLiteral { name, class, span } => {
                let result = self.alloc(ValueKind::Object(Some(*class)));
                self.instructions.push(Instr::SymbolLiteral {
                    dst: result.reg,
                    name: name.clone(),
                    class: *class,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::VectorLiteral {
                elements,
                class,
                span,
            } => {
                let mut element_regs = Vec::with_capacity(elements.len());
                for element in elements {
                    let element_span = element.span();
                    let element = self.lower_expr(element)?;
                    let element = self.box_any(element, element_span)?;
                    element_regs.push(element.reg);
                }
                let result = self.alloc(ValueKind::Object(Some(*class)));
                self.instructions.push(Instr::VectorLiteral {
                    dst: result.reg,
                    elements: element_regs,
                    class: *class,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::Values { .. } => Err(invalid_semantic(
                "multiple values cannot be used in a scalar expression",
            )),
            sem::Expr::Local {
                local,
                result_kind,
                callable_signature,
                span,
            } => {
                let value = self.read_local(expr, *local, *span)?;
                let expected = self.value_kind_with_callable_signature(
                    *result_kind,
                    callable_signature.as_ref(),
                )?;
                let binding = match self.closure {
                    Some(closure) => typing::Binding::ClosureLocal {
                        closure,
                        local: *local,
                    },
                    None => typing::Binding::Local(*local),
                };
                if let Some(value) = self.proved_read(value, expected, binding, *span) {
                    return Ok(value);
                }
                self.coerce_value(value, expected, *span)
            }
            sem::Expr::Capture {
                capture,
                result_kind,
                callable_signature,
                span,
            } => {
                let env = self
                    .env
                    .ok_or_else(|| invalid_semantic("capture read outside closure body"))?;
                let capture_info = self
                    .captures
                    .get(capture.0 as usize)
                    .ok_or_else(|| invalid_semantic("capture id is out of range"))?;
                let kind = self.value_kind_with_callable_signature(
                    capture_info.kind,
                    capture_info.callable_signature.as_ref(),
                )?;
                let result = if capture_info.shared {
                    let cell = self.capture_cell(env, *capture, *span);
                    self.cell_get(cell, kind, *span)
                } else {
                    let result = self.alloc(kind);
                    self.instructions.push(Instr::CaptureGet {
                        dst: result.reg,
                        env: env.reg,
                        index: capture.0 as usize,
                        kind,
                        span: *span,
                    });
                    if matches!(kind, ValueKind::Closure(_)) {
                        self.proven_callables.push(result.reg);
                    }
                    result
                };
                let expected = self.value_kind_with_callable_signature(
                    *result_kind,
                    callable_signature.as_ref(),
                )?;
                if let Some(closure) = self.closure
                    && let Some(result) = self.proved_read(
                        result,
                        expected,
                        typing::Binding::Capture {
                            closure,
                            capture: *capture,
                        },
                        *span,
                    )
                {
                    return Ok(result);
                }
                self.coerce_value(result, expected, *span)
            }
            sem::Expr::SlotDefault {
                class,
                slot,
                result_kind,
                callable_signature,
                span,
            } => {
                let callee = self
                    .ids
                    .slot_initializers
                    .iter()
                    .find(|(owner, id, _)| owner == class && id == slot)
                    .map(|(_, _, function)| *function)
                    .ok_or_else(|| invalid_semantic("slot default has no function"))?;
                let kind = self.value_kind_with_callable_signature(
                    *result_kind,
                    callable_signature.as_ref(),
                )?;
                let result = self.alloc(kind);
                self.instructions.push(Instr::Call {
                    dsts: vec![result.reg],
                    callee,
                    args: Vec::new(),
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::ConstantRef { constant, span, .. } => {
                if self
                    .active_constants
                    .iter()
                    .any(|active| active == constant)
                {
                    return Err(invalid_semantic("constant initializer cycle"));
                }
                let constant_info = self
                    .module
                    .constants
                    .get(constant.0 as usize)
                    .ok_or_else(|| invalid_semantic("constant id is out of range"))?;
                let expected = self.value_kind_with_callable_signature(
                    constant_info.result_kind,
                    constant_info.callable_signature.as_ref(),
                )?;
                if let Some(Some(initializer)) =
                    self.ids.constant_initializers.get(constant.0 as usize)
                {
                    return self.read_constant_cell(constant_info, *initializer, expected, *span);
                }
                // A constant that folds is its value wherever it is read.
                self.active_constants.push(*constant);
                let owner = self.owner.replace(constant_info.definition);
                let site_owner = self.site_owner.replace(constant_info.definition);
                let lowered = self.lower_expr(&constant_info.value);
                self.owner = owner;
                self.site_owner = site_owner;
                self.active_constants.pop();
                self.coerce_value(lowered?, expected, *span)
            }
            sem::Expr::ClassObject { class, span } => self.lower_class_meta_object(*class, *span),
            sem::Expr::TypeObject {
                object,
                class,
                span,
            } => self.lower_type_object(object.clone(), *class, *span),
            sem::Expr::GenericFunctionObject { generic, span } => {
                self.lower_generic_meta_object(*generic, *span)
            }
            sem::Expr::KnownCallable { callable, span } => {
                self.lower_known_callable(*callable, *span)
            }
            sem::Expr::Closure {
                closure,
                captures,
                span,
                ..
            } => self.lower_closure_value(*closure, captures, *span),
            sem::Expr::IntrinsicCall {
                intrinsic,
                args,
                result_kind,
                span,
            } => self.lower_intrinsic_call(*intrinsic, args, *result_kind, *span),
            sem::Expr::HostCall {
                function,
                args,
                result_kind,
                span,
            } => {
                let function_info = self
                    .module
                    .host_functions
                    .get(function.0 as usize)
                    .ok_or_else(|| invalid_semantic("host function id is out of range"))?;
                let args = self.lower_args_with_expected(
                    args,
                    &function_info.param_kinds,
                    &vec![None; function_info.param_kinds.len()],
                )?;
                let kind = self.value_kind(*result_kind)?;
                let result = self.alloc(kind);
                self.instructions.push(Instr::HostCall {
                    dst: result.reg,
                    function: *function,
                    args,
                    kind,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::DirectCall {
                function,
                args,
                span,
            } => {
                let function_info = self
                    .module
                    .functions
                    .get(function.0 as usize)
                    .ok_or_else(|| invalid_semantic("function id is out of range"))?;
                let args = self.lower_args_with_expected(
                    args,
                    &function_info.param_kinds,
                    &function_info.param_callable_sigs,
                )?;
                if function_info.result_kinds.len() != 1 {
                    return Err(invalid_semantic(
                        "multiple-value function call used in a scalar expression",
                    ));
                }
                let result = self.alloc(
                    self.value_kind_with_callable_signature(
                        function_info.result_kinds[0],
                        function_info
                            .result_callable_sigs
                            .first()
                            .and_then(|signature| signature.as_ref()),
                    )?,
                );
                self.instructions.push(Instr::Call {
                    dsts: vec![result.reg],
                    callee: self
                        .ids
                        .functions
                        .get(function.0 as usize)
                        .copied()
                        .ok_or_else(|| invalid_semantic("function id is out of range"))?,
                    args,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::GenericCall {
                generic,
                args,
                span,
                site,
            } => {
                let generic_info = self
                    .module
                    .generics
                    .get(generic.0 as usize)
                    .ok_or_else(|| invalid_semantic("generic id is out of range"))?;
                if let Some(result) = self.lower_numeric_send(expr)? {
                    let kind = self.value_kind(generic_info.result_kinds[0])?;
                    return self.coerce_value(result, kind, *span);
                }
                if let Some(result) =
                    self.lower_kernel_collection_send(generic_info, args, *site, *span)?
                {
                    let kind = self.value_kind(generic_info.result_kinds[0])?;
                    return self.coerce_value(result, kind, *span);
                }
                let args = self.lower_generic_args(args, generic_info)?;
                if generic_info.result_kinds.len() != 1 {
                    return Err(invalid_semantic(
                        "multiple-value generic call used in a scalar expression",
                    ));
                }
                let result = self.alloc(self.value_kind(generic_info.result_kinds[0])?);
                self.send(generic_info, args, vec![result.reg], *span, Some(*site))?;
                Ok(result)
            }
            sem::Expr::CallableCall {
                callable,
                args,
                arguments,
                arg_kinds,
                keywords,
                result_kinds,
                span,
                ..
            } => {
                if result_kinds.len() != 1 {
                    return Err(invalid_semantic(
                        "multiple-value callable call used in a scalar expression",
                    ));
                }
                let mut results = self.lower_callable_results(
                    callable,
                    args,
                    *arguments,
                    arg_kinds,
                    keywords,
                    result_kinds,
                    *span,
                )?;
                Ok(results.remove(0))
            }
            sem::Expr::Signal {
                condition,
                condition_class,
                result_kinds,
                span,
                ..
            } => self.lower_signal(condition, *condition_class, result_kinds, *span),
            sem::Expr::ClassOf {
                object,
                class,
                span,
            } => {
                let object = self.lower_expr(object)?;
                let result = self.alloc(ValueKind::ClassObject(Some(*class)));
                if is_unboxed(object.kind) {
                    self.emit_class_meta_object(result.reg, *class, *span);
                } else {
                    let class_id = self.alloc(ValueKind::U64);
                    self.instructions.push(Instr::ClassOf {
                        dst: class_id.reg,
                        object: object.reg,
                        input: object.kind,
                        span: *span,
                    });
                    self.instructions.push(Instr::RuntimeCall {
                        dst: result.reg,
                        op: RuntimeOp::ClassMetaObject,
                        args: vec![class_id.reg],
                        kind: result.kind,
                        span: *span,
                    });
                }
                Ok(result)
            }
            sem::Expr::InstanceOf {
                value,
                class,
                site,
                span,
                ..
            } => {
                let value = self.lower_expr(value)?;
                if let Some(outcome) = self.decided_test(*site) {
                    return Ok(self.decided_test_value(*site, outcome, *span));
                }
                if is_unboxed(value.kind) {
                    let result = self.alloc(ValueKind::Bool);
                    self.instructions.push(Instr::ConstBool {
                        dst: result.reg,
                        value: is_scalar_value_class(self.module, value.kind, *class),
                        span: *span,
                    });
                    return Ok(result);
                }
                if let ValueKind::Object(Some(actual)) = value.kind
                    && self.module.is_same_or_subclass(actual, *class)
                {
                    let result = self.alloc(ValueKind::Bool);
                    self.instructions.push(Instr::ConstBool {
                        dst: result.reg,
                        value: true,
                        span: *span,
                    });
                    return Ok(result);
                }
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::InstanceOf {
                    dst: result.reg,
                    value: value.reg,
                    input: value.kind,
                    class: *class,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::InstanceOfLimited {
                value,
                range,
                site,
                span,
            } => {
                let value = self.lower_expr(value)?;
                if let Some(outcome) = self.decided_test(*site) {
                    return Ok(self.decided_test_value(*site, outcome, *span));
                }
                Ok(self.lower_limited_membership(value, *range, *span))
            }
            sem::Expr::CheckUnion {
                value,
                union,
                site,
                span,
            } => {
                let value = self.lower_expr(value)?;
                let value = self.box_any(value, *span)?;
                if self.proved(*site) {
                    self.record(*site, CheckCodegen::Elided);
                    return Ok(value);
                }
                let union = self
                    .module
                    .union_type_object(*union)
                    .cloned()
                    .ok_or_else(|| invalid_semantic("a union check names no union"))?;
                let type_error =
                    self.type_error(TypeErrorKind::Cast, union.clone(), Some(*site), *span);
                self.check_union(value, &union, type_error, *span)
            }
            sem::Expr::Cast {
                value,
                class,
                site,
                span,
                ..
            } => {
                // A proved numeric send already has its method's result, so
                // a cast to that result's class has nothing to unbox.
                let value = match self.lower_numeric_send(value)? {
                    Some(result)
                        if *class == sem::OBJECT_CLASS_ID
                            || is_scalar_value_class(self.module, result.kind, *class) =>
                    {
                        result
                    }
                    Some(result) => self.box_any(result, *span)?,
                    None => self.lower_expr(value)?,
                };
                if *class == sem::OBJECT_CLASS_ID {
                    return self.box_any(value, *span);
                }
                if is_scalar_value_class(self.module, value.kind, *class) {
                    return Ok(value);
                }
                if value.kind == ValueKind::Any
                    && let Some(kind) = scalar_kind_for_class(self.module, *class)
                {
                    let type_error = self.type_error(
                        TypeErrorKind::Cast,
                        class_expected(*class),
                        Some(*site),
                        *span,
                    );
                    return Ok(self.unbox(value, *class, kind, type_error, *span));
                }
                // A static upcast needs no check, but the value now has the
                // cast's class, as semantic analysis says: joins compare it.
                if let ValueKind::Object(Some(actual)) = value.kind
                    && self.module.is_same_or_subclass(actual, *class)
                {
                    return Ok(Value {
                        kind: ValueKind::Object(Some(*class)),
                        ..value
                    });
                }
                // A proved cast between object registers reuses its operand.
                // A boxed `<object>` still needs the host to unwrap it, and
                // the unwrap checks the class on the way, so it stays.
                if matches!(value.kind, ValueKind::Object(_)) && self.proved(*site) {
                    self.record(*site, CheckCodegen::Elided);
                    return Ok(Value {
                        kind: ValueKind::Object(Some(*class)),
                        ..value
                    });
                }
                let type_error = self.type_error(
                    TypeErrorKind::Cast,
                    class_expected(*class),
                    Some(*site),
                    *span,
                );
                let result = self.alloc(ValueKind::Object(Some(*class)));
                self.instructions.push(Instr::CastObject {
                    dst: result.reg,
                    value: value.reg,
                    input: value.kind,
                    class: *class,
                    type_error,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::MakeObject {
                class,
                class_id,
                fields,
                span,
                ..
            } => {
                // A class literal names the class it makes, and reading it
                // does nothing else, so it is not read: its metaobject
                // would be a host call and an allocation per `make`. Any
                // other class expression runs for what it does.
                if !matches!(**class, sem::Expr::ClassObject { .. }) {
                    let _ = self.lower_expr(class)?;
                }
                let class_info = self
                    .module
                    .classes
                    .get(class_id.0 as usize)
                    .ok_or_else(|| invalid_semantic("class id is out of range"))?;
                let mut field_regs = Vec::with_capacity(class_info.initialization_plan.steps.len());
                for step in &class_info.initialization_plan.steps {
                    let slot = class_info
                        .effective_slots
                        .get(step.slot.0 as usize)
                        .ok_or_else(|| invalid_semantic("initialization slot is out of range"))?;
                    let Some(field) = fields.iter().find(|field| field.slot == step.slot) else {
                        return Err(invalid_semantic("missing object field"));
                    };
                    let value = self.lower_expr(&field.value)?;
                    field_regs.push(self.field_value(slot.kind, value, field.span)?.reg);
                }
                let result = self.alloc(ValueKind::Object(Some(*class_id)));
                self.instructions.push(Instr::MakeObject {
                    dst: result.reg,
                    class: *class_id,
                    fields: field_regs,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::MakeRuntimeClass {
                class,
                bound,
                init_args,
                candidates,
                span,
            } => self.lower_make_runtime_class(class, *bound, init_args, candidates, *span),
            sem::Expr::AccessorCall {
                receiver,
                class,
                slot,
                result_kind,
                span,
                ..
            } => {
                let receiver = self.lower_expr(receiver)?;
                let kind = self.value_kind(*result_kind)?;
                let result = self.alloc(kind);
                self.instructions.push(Instr::ReadSlot {
                    dst: result.reg,
                    receiver: receiver.reg,
                    class: *class,
                    slot: *slot,
                    kind,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::SlotWrite {
                receiver,
                value,
                class,
                slot,
                result_kind,
                span,
                ..
            } => {
                let receiver = self.lower_expr(receiver)?;
                let value = self.lower_expr(value)?;
                let kind = self.value_kind(*result_kind)?;
                let value = self.coerce_value(value, kind, *span)?;
                let result = self.alloc(kind);
                self.instructions.push(Instr::WriteSlot {
                    dst: result.reg,
                    receiver: receiver.reg,
                    value: value.reg,
                    class: *class,
                    slot: *slot,
                    kind,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::Binary {
                op,
                kind,
                lhs,
                rhs,
                site,
                span,
            } => {
                // Sem rejects constant shift counts outside 0..=31.
                let constant_count = matches!(**rhs, sem::Expr::Const32 { .. });
                let lhs = self.lower_expr(lhs)?;
                let rhs = self.lower_expr(rhs)?;
                // Typing proved the result fits, or the shift count is in
                // range: the check can go.
                let unchecked = site.filter(|site| self.proved(*site));
                if op.is_wrapping() || op.is_bitwise() {
                    if op.is_shift() && !constant_count {
                        match unchecked {
                            Some(site) => self.record(site, CheckCodegen::Elided),
                            None => {
                                let type_error = self.type_error(
                                    TypeErrorKind::Range,
                                    shift_count_expected(),
                                    *site,
                                    *span,
                                );
                                return self.lower_checked_shift(
                                    *op, *kind, lhs, rhs.reg, type_error, *span,
                                );
                            }
                        }
                    }
                    return self.lower_bit_operation(*op, *kind, lhs, rhs.reg, *span);
                }
                let not_arithmetic = || invalid_semantic("integer division has no lowering");
                if *op == sem::BinaryOp::Pow {
                    return self.lower_power(*kind, lhs, rhs, unchecked, *site, *span);
                }
                match kind {
                    sem::NumericKind::Integer => {
                        let op = match op {
                            sem::BinaryOp::Add => I64ArithOp::Add,
                            sem::BinaryOp::Sub => I64ArithOp::Sub,
                            sem::BinaryOp::Mul => I64ArithOp::Mul,
                            _ => return Err(not_arithmetic()),
                        };
                        if let Some(site) = unchecked {
                            self.record(site, CheckCodegen::Specialized);
                            return Ok(
                                self.lower_unchecked_integer_arith(op, lhs.reg, rhs.reg, *span)
                            );
                        }
                        let type_error = self.overflow_error(ValueKind::I64, *site, *span);
                        Ok(self.lower_checked_integer_arith(
                            op,
                            lhs.reg,
                            rhs.reg,
                            vec![lhs.reg, rhs.reg],
                            type_error,
                            *span,
                        ))
                    }
                    sem::NumericKind::Float => {
                        let op = match op {
                            sem::BinaryOp::Add => F64BinaryOp::Add,
                            sem::BinaryOp::Sub => F64BinaryOp::Sub,
                            sem::BinaryOp::Mul => F64BinaryOp::Mul,
                            sem::BinaryOp::Div => F64BinaryOp::Div,
                            _ => return Err(not_arithmetic()),
                        };
                        let result = self.alloc(ValueKind::F64);
                        self.instructions.push(Instr::F64Binary {
                            dst: result.reg,
                            op,
                            lhs: lhs.reg,
                            rhs: rhs.reg,
                            span: *span,
                        });
                        Ok(result)
                    }
                    sem::NumericKind::SingleFloat => {
                        let op = match op {
                            sem::BinaryOp::Add => Num32BinaryOp::F32Add,
                            sem::BinaryOp::Sub => Num32BinaryOp::F32Sub,
                            sem::BinaryOp::Mul => Num32BinaryOp::F32Mul,
                            sem::BinaryOp::Div => Num32BinaryOp::F32Div,
                            _ => return Err(not_arithmetic()),
                        };
                        Ok(self.num32_binary(op, lhs.reg, rhs.reg, ValueKind::F32, *span))
                    }
                    sem::NumericKind::I32 | sem::NumericKind::U32 => {
                        let unsigned = *kind == sem::NumericKind::U32;
                        if let Some(site) = unchecked {
                            let op = match (op, unsigned) {
                                (sem::BinaryOp::Add, false) => Num32BinaryOp::I32Add,
                                (sem::BinaryOp::Sub, false) => Num32BinaryOp::I32Sub,
                                (sem::BinaryOp::Mul, false) => Num32BinaryOp::I32Mul,
                                (sem::BinaryOp::Add, true) => Num32BinaryOp::U32Add,
                                (sem::BinaryOp::Sub, true) => Num32BinaryOp::U32Sub,
                                (sem::BinaryOp::Mul, true) => Num32BinaryOp::U32Mul,
                                _ => return Err(not_arithmetic()),
                            };
                            self.record(site, CheckCodegen::Specialized);
                            return Ok(self.num32_binary(op, lhs.reg, rhs.reg, lhs.kind, *span));
                        }
                        let op = match (op, unsigned) {
                            (sem::BinaryOp::Add, false) => Num32CheckedOp::I32AddOvf,
                            (sem::BinaryOp::Sub, false) => Num32CheckedOp::I32SubOvf,
                            (sem::BinaryOp::Mul, false) => Num32CheckedOp::I32MulOvf,
                            (sem::BinaryOp::Add, true) => Num32CheckedOp::U32AddOvf,
                            (sem::BinaryOp::Sub, true) => Num32CheckedOp::U32SubOvf,
                            (sem::BinaryOp::Mul, true) => Num32CheckedOp::U32MulOvf,
                            _ => return Err(not_arithmetic()),
                        };
                        let type_error = self.overflow_error(lhs.kind, *site, *span);
                        let operands = vec![lhs.reg, rhs.reg];
                        Ok(self.lower_checked_num32_arith(
                            op, lhs, rhs.reg, operands, type_error, *span,
                        ))
                    }
                }
            }
            sem::Expr::FloatCall {
                builtin,
                args,
                span,
            } => self.lower_float_call(*builtin, args, *span),
            sem::Expr::Convert {
                to,
                value,
                site,
                span,
                ..
            } => {
                let value = self.lower_expr(value)?;
                if self.proved(*site)
                    && let Some(converted) = self.convert_in_range(value, *to, *span)
                {
                    self.record(*site, CheckCodegen::Specialized);
                    return Ok(converted);
                }
                self.convert_number(value, *to, Some(*site), *span)
            }
            sem::Expr::CheckRange {
                value,
                range,
                site,
                span,
                ..
            } => {
                let value = self.lower_expr(value)?;
                let value = match value.kind {
                    ValueKind::I32 | ValueKind::U32 => self.widen_integer(value, *span),
                    _ => value,
                };
                if self.proved(*site) {
                    self.record(*site, CheckCodegen::Elided);
                    return Ok(value);
                }
                let type_error = self.type_error(
                    TypeErrorKind::Range,
                    range_expected(*range),
                    Some(*site),
                    *span,
                );
                Ok(self.lower_range_check(value, *range, type_error, *span))
            }
            sem::Expr::Negate {
                kind,
                value,
                site,
                span,
            } => {
                let value = self.lower_expr(value)?;
                let unchecked = site.filter(|site| self.proved(*site));
                match kind {
                    sem::NumericKind::Integer => {
                        // `execution_tape` has no `i64.neg`; `0 - x` is exact
                        // except for `i64::MIN`, which overflows.
                        let zero = self.alloc(ValueKind::I64);
                        self.instructions.push(Instr::ConstI64 {
                            dst: zero.reg,
                            value: 0,
                            span: *span,
                        });
                        if let Some(site) = unchecked {
                            self.record(site, CheckCodegen::Specialized);
                            return Ok(self.lower_unchecked_integer_arith(
                                I64ArithOp::Sub,
                                zero.reg,
                                value.reg,
                                *span,
                            ));
                        }
                        let type_error = self.overflow_error(ValueKind::I64, *site, *span);
                        Ok(self.lower_checked_integer_arith(
                            I64ArithOp::Sub,
                            zero.reg,
                            value.reg,
                            vec![value.reg],
                            type_error,
                            *span,
                        ))
                    }
                    sem::NumericKind::Float => {
                        let result = self.alloc(ValueKind::F64);
                        self.instructions.push(Instr::F64Unary {
                            dst: result.reg,
                            op: F64UnaryOp::Neg,
                            src: value.reg,
                            span: *span,
                        });
                        Ok(result)
                    }
                    sem::NumericKind::SingleFloat => Ok(self.num32_unary(
                        Num32UnaryOp::F32Neg,
                        value.reg,
                        ValueKind::F32,
                        *span,
                    )),
                    sem::NumericKind::I32 => {
                        // `0 - x` overflows only for `i32::MIN`.
                        let zero = self.alloc(ValueKind::I32);
                        self.instructions.push(Instr::Const32 {
                            dst: zero.reg,
                            value: sem::Number32::I32(0),
                            span: *span,
                        });
                        if let Some(site) = unchecked {
                            self.record(site, CheckCodegen::Specialized);
                            return Ok(self.num32_binary(
                                Num32BinaryOp::I32Sub,
                                zero.reg,
                                value.reg,
                                ValueKind::I32,
                                *span,
                            ));
                        }
                        let type_error = self.overflow_error(ValueKind::I32, *site, *span);
                        Ok(self.lower_checked_num32_arith(
                            Num32CheckedOp::I32SubOvf,
                            zero,
                            value.reg,
                            vec![value.reg],
                            type_error,
                            *span,
                        ))
                    }
                    sem::NumericKind::U32 => Err(invalid_semantic(
                        "`<u32>` negation is promoted to `<integer>` before lowering",
                    )),
                }
            }
            sem::Expr::MixedCompare {
                op,
                lhs_kind,
                lhs,
                rhs,
                span,
            } => {
                let lhs = self.lower_expr(lhs)?;
                let rhs = self.lower_expr(rhs)?;
                // Operands are evaluated in source order; the comparison is
                // then phrased with the integer on the left.
                let (integer, float, op) = match lhs_kind {
                    sem::NumericKind::Integer => (lhs.reg, rhs.reg, *op),
                    sem::NumericKind::Float => (rhs.reg, lhs.reg, op.reversed()),
                    sem::NumericKind::I32
                    | sem::NumericKind::U32
                    | sem::NumericKind::SingleFloat => {
                        return Err(invalid_semantic(
                            "exact mixed comparisons take an `<integer>` and a binary64 float",
                        ));
                    }
                };
                Ok(self.lower_exact_integer_float_compare(op, integer, float, *span))
            }
            sem::Expr::Compare {
                op,
                kind,
                lhs,
                rhs,
                span,
            } => {
                let lhs = self.lower_expr(lhs)?;
                let rhs = self.lower_expr(rhs)?;
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(match kind {
                    sem::NumericKind::Integer => Instr::I64Compare {
                        dst: result.reg,
                        op: *op,
                        lhs: lhs.reg,
                        rhs: rhs.reg,
                        span: *span,
                    },
                    sem::NumericKind::Float => Instr::F64Compare {
                        dst: result.reg,
                        op: *op,
                        lhs: lhs.reg,
                        rhs: rhs.reg,
                        span: *span,
                    },
                    kind @ (sem::NumericKind::I32
                    | sem::NumericKind::U32
                    | sem::NumericKind::SingleFloat) => Instr::Num32Binary {
                        dst: result.reg,
                        op: num32_compare(*kind, *op),
                        lhs: lhs.reg,
                        rhs: rhs.reg,
                        span: *span,
                    },
                });
                Ok(result)
            }
            sem::Expr::ValueEqual {
                lhs,
                rhs,
                kind,
                span,
            } => {
                let lhs = self.lower_expr(lhs)?;
                let rhs = self.lower_expr(rhs)?;
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::ValueEqual {
                    dst: result.reg,
                    lhs: lhs.reg,
                    rhs: rhs.reg,
                    kind: self.value_kind(*kind)?,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::Identical { lhs, rhs, span } => {
                let lhs = self.lower_expr(lhs)?;
                if lhs.kind == ValueKind::Bool {
                    let rhs = self.lower_expr(rhs)?;
                    if rhs.kind == ValueKind::Bool {
                        return Ok(self.booleans_identical(lhs, rhs, *span));
                    }
                    let lhs = self.box_any(lhs, *span)?;
                    let rhs = self.box_any(rhs, *span)?;
                    let result = self.alloc(ValueKind::Bool);
                    self.instructions.push(Instr::Identical {
                        dst: result.reg,
                        lhs: lhs.reg,
                        rhs: rhs.reg,
                        by_handle: false,
                        span: *span,
                    });
                    return Ok(result);
                }
                let rhs = self.lower_expr(rhs)?;
                let by_handle = self.by_handle(lhs.kind) || self.by_handle(rhs.kind);
                let lhs = self.box_any(lhs, *span)?;
                let rhs = self.box_any(rhs, *span)?;
                let result = self.alloc(ValueKind::Bool);
                self.instructions.push(Instr::Identical {
                    dst: result.reg,
                    lhs: lhs.reg,
                    rhs: rhs.reg,
                    by_handle,
                    span: *span,
                });
                Ok(result)
            }
            sem::Expr::AssignLocal {
                local,
                result_kind,
                callable_signature,
                value,
                span,
            } => self.lower_assign_local(
                *local,
                *result_kind,
                callable_signature.as_ref(),
                value,
                *span,
            ),
            sem::Expr::AssignCapture {
                capture,
                result_kind,
                callable_signature,
                value,
                span,
            } => self.lower_assign_capture(
                *capture,
                *result_kind,
                callable_signature.as_ref(),
                value,
                *span,
            ),
            sem::Expr::If { .. }
            | sem::Expr::Handle { .. }
            | sem::Expr::Block { .. }
            | sem::Expr::Discard { .. }
            | sem::Expr::Loop { .. } => {
                let mut results = self.lower_results_expr(expr)?;
                if results.len() != 1 {
                    return Err(invalid_semantic(
                        "multiple-value join used in a scalar expression",
                    ));
                }
                Ok(results.remove(0))
            }
            sem::Expr::Error { .. } => Err(invalid_semantic("semantic expression is invalid")),
        }
    }

    /// `lhs == rhs` for two unboxed booleans, without boxing either: it is
    /// `rhs` where `lhs` is true and the negation of `rhs` where it is false.
    pub(super) fn booleans_identical(&mut self, lhs: Value, rhs: Value, span: Span) -> Value {
        let result = self.alloc(ValueKind::Bool);
        let lhs_true = self.alloc_label();
        let lhs_false = self.alloc_label();
        let rhs_true = self.alloc_label();
        let rhs_false = self.alloc_label();
        let join = self.alloc_label();
        self.instructions.push(Instr::Branch {
            cond: lhs.reg,
            then_label: lhs_true,
            else_label: lhs_false,
            span,
        });
        self.instructions.push(Instr::Label { label: lhs_true });
        self.instructions.push(Instr::Move {
            dst: result.reg,
            src: rhs.reg,
            span,
        });
        self.instructions.push(Instr::Jump { label: join, span });
        self.instructions.push(Instr::Label { label: lhs_false });
        self.instructions.push(Instr::Branch {
            cond: rhs.reg,
            then_label: rhs_true,
            else_label: rhs_false,
            span,
        });
        for (label, value) in [(rhs_true, false), (rhs_false, true)] {
            self.instructions.push(Instr::Label { label });
            self.instructions.push(Instr::ConstBool {
                dst: result.reg,
                value,
                span,
            });
            self.instructions.push(Instr::Jump { label: join, span });
        }
        self.instructions.push(Instr::Label { label: join });
        result
    }

    pub(super) fn lower_results_expr(
        &mut self,
        expr: &sem::Expr,
    ) -> Result<Vec<Value>, LowerError> {
        match expr {
            sem::Expr::Values { values, .. } => {
                values.iter().map(|value| self.lower_expr(value)).collect()
            }
            sem::Expr::DirectCall {
                function,
                args,
                span,
            } => {
                let function_info = self
                    .module
                    .functions
                    .get(function.0 as usize)
                    .ok_or_else(|| invalid_semantic("function id is out of range"))?;
                if function_info.result_kinds.len() == 1 {
                    return Ok(vec![self.lower_expr(expr)?]);
                }
                let args = self.lower_args_with_expected(
                    args,
                    &function_info.param_kinds,
                    &function_info.param_callable_sigs,
                )?;
                let rets = self.value_kinds(&function_info.result_kinds)?;
                let results = rets
                    .iter()
                    .copied()
                    .map(|kind| self.alloc(kind))
                    .collect::<Vec<_>>();
                self.instructions.push(Instr::Call {
                    dsts: results.iter().map(|result| result.reg).collect(),
                    callee: self
                        .ids
                        .functions
                        .get(function.0 as usize)
                        .copied()
                        .ok_or_else(|| invalid_semantic("function id is out of range"))?,
                    args,
                    span: *span,
                });
                Ok(results)
            }
            sem::Expr::GenericCall {
                generic,
                args,
                span,
                site,
            } => {
                let generic_info = self
                    .module
                    .generics
                    .get(generic.0 as usize)
                    .ok_or_else(|| invalid_semantic("generic id is out of range"))?;
                if generic_info.result_kinds.len() == 1 {
                    return Ok(vec![self.lower_expr(expr)?]);
                }
                let args = self.lower_generic_args(args, generic_info)?;
                let rets = self.value_kinds(&generic_info.result_kinds)?;
                let results = rets
                    .iter()
                    .copied()
                    .map(|kind| self.alloc(kind))
                    .collect::<Vec<_>>();
                self.send(
                    generic_info,
                    args,
                    results.iter().map(|result| result.reg).collect(),
                    *span,
                    Some(*site),
                )?;
                Ok(results)
            }
            sem::Expr::CallableCall {
                callable,
                args,
                arguments,
                arg_kinds,
                keywords,
                result_kinds,
                span,
                ..
            } => self.lower_callable_results(
                callable,
                args,
                *arguments,
                arg_kinds,
                keywords,
                result_kinds,
                *span,
            ),
            sem::Expr::Signal {
                condition,
                condition_class,
                result_kinds,
                span,
                ..
            } => self.lower_signal_results(condition, *condition_class, result_kinds, *span),
            sem::Expr::If {
                condition,
                refinement,
                then_branch,
                else_branch,
                span,
            } => {
                let result_kinds = self.module.expr_kinds(expr);
                self.lower_results_if(
                    &result_kinds,
                    condition,
                    *refinement,
                    then_branch,
                    else_branch,
                    *span,
                )
            }
            sem::Expr::Discard { value, .. } => {
                let _ = self.lower_results_expr(value)?;
                Ok(Vec::new())
            }
            sem::Expr::Handle {
                body,
                restart,
                span,
            } => self.lower_handle_results(body, restart, *span),
            sem::Expr::Block {
                exit,
                body,
                cleanup,
                span,
            } => {
                let result_kinds = self.module.expr_kinds(expr);
                self.lower_block_expr_results(
                    &result_kinds,
                    exit.as_ref(),
                    body,
                    cleanup.as_deref(),
                    *span,
                )
            }
            sem::Expr::Loop {
                kind,
                test,
                body,
                span,
            } => self.lower_loop(*kind, test, body, *span),
            _ => Ok(vec![self.lower_expr(expr)?]),
        }
    }

    /// Lowers an `if` whose result has the semantic join `result_kinds` of
    /// its branches; each branch converts its values to that join.
    ///
    /// A `refinement` that unboxes a local applies to the true branch: see
    /// [`Self::enter_refinement`].
    pub(super) fn lower_results_if(
        &mut self,
        result_kinds: &[sem::ValueKind],
        condition: &sem::Expr,
        refinement: Option<sem::Refinement>,
        then_branch: &sem::Expr,
        else_branch: &sem::Expr,
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let decided = match condition {
            sem::Expr::InstanceOf { site, .. } | sem::Expr::InstanceOfLimited { site, .. } => {
                self.decided_test(*site)
            }
            _ => None,
        };
        let test_span = condition.span();
        let condition = self.lower_expr(condition)?;
        if condition.kind != ValueKind::Bool {
            return Err(invalid_semantic("if condition is not bool"));
        }
        if let Some(outcome) = decided {
            if !outcome {
                return self.lower_one_branch(result_kinds, else_branch, then_branch);
            }
            let entered = self.enter_refinement(refinement, then_branch, test_span)?;
            let values = self.lower_one_branch(result_kinds, then_branch, else_branch);
            self.leave_refinement(entered);
            return values;
        }

        let then_label = self.alloc_label();
        let else_label = self.alloc_label();
        let join_label = self.alloc_label();
        self.instructions.push(Instr::Branch {
            cond: condition.reg,
            then_label,
            else_label,
            span,
        });

        self.instructions.push(Instr::Label { label: then_label });
        let entered = self.enter_refinement(refinement, then_branch, test_span)?;
        let then_values = self.lower_results_expr(then_branch)?;
        let results = self
            .value_kinds(result_kinds)?
            .into_iter()
            .map(|kind| self.alloc(kind))
            .collect::<Vec<_>>();
        if then_values.len() != results.len() {
            return Err(invalid_semantic("if branch result arities differ"));
        }
        let then_reachable = then_values.iter().all(|value| value.reachable);
        if then_reachable {
            self.move_results(&results, &then_values, then_branch.span())?;
            self.instructions.push(Instr::Jump {
                label: join_label,
                span,
            });
        }
        self.leave_refinement(entered);

        self.instructions.push(Instr::Label { label: else_label });
        let else_values = self.lower_results_expr(else_branch)?;
        if else_values.len() != results.len() {
            return Err(invalid_semantic("if branch result arities differ"));
        }
        let else_reachable = else_values.iter().all(|value| value.reachable);
        if else_reachable {
            self.move_results(&results, &else_values, else_branch.span())?;
            self.instructions.push(Instr::Jump {
                label: join_label,
                span,
            });
        }

        self.instructions.push(Instr::Label { label: join_label });
        Ok(results
            .into_iter()
            .map(|result| Value {
                reachable: then_reachable || else_reachable,
                ..result
            })
            .collect())
    }

    /// Applies a true-branch `refinement` that unboxes a local: the boxed
    /// register unboxes once, at the top of `branch`, and every read of the
    /// local there uses the scalar. Without this, each read would unbox on
    /// its own. Returns what [`Self::leave_refinement`] restores.
    ///
    /// The `instance?` test that guards the branch passed (or typing proved
    /// it), so the value is an instance of the scalar's class and the unbox
    /// cannot fail; see `true_branch_refinement` in [`crate::sem`] for why
    /// every `<integer>` unboxes to `i64`. A branch that never reads the
    /// local does not unbox it.
    pub(super) fn enter_refinement(
        &mut self,
        refinement: Option<sem::Refinement>,
        branch: &sem::Expr,
        span: Span,
    ) -> Result<Option<(sem::LocalId, Value)>, LowerError> {
        let Some(refinement) = refinement else {
            return Ok(None);
        };
        let kind = self.value_kind(refinement.kind)?;
        let index = refinement.local.0 as usize;
        let Some(boxed) = self.local_regs.get(index).copied().flatten() else {
            return Ok(None);
        };
        if boxed.kind != ValueKind::Any
            || !is_unboxed(kind)
            || !facts::reads_local(branch, refinement.local)
        {
            return Ok(None);
        }
        let class = scalar_concrete_class(self.module, kind)
            .ok_or_else(|| invalid_semantic("refined scalar kind has no class"))?;
        // The test that refined the local proved the class, so this cannot
        // fail.
        let type_error = self.coercion_error(class_expected(class), span);
        let unboxed = self.unbox(boxed, class, kind, type_error, span);
        self.unboxed_locals.push((unboxed.reg, boxed.reg));
        self.local_regs[index] = Some(unboxed);
        Ok(Some((refinement.local, boxed)))
    }

    /// Ends a refinement [`Self::enter_refinement`] applied: reads of the
    /// local see its boxed register again.
    pub(super) fn leave_refinement(&mut self, entered: Option<(sem::LocalId, Value)>) {
        if let Some((local, boxed)) = entered {
            self.unboxed_locals.pop();
            if let Some(slot) = self.local_regs.get_mut(local.0 as usize) {
                *slot = Some(boxed);
            }
        }
    }

    /// Lowers the one branch of an `if` that typing proved its test takes.
    ///
    /// The other branch is not emitted; its checks are recorded as elided.
    /// Closures it creates are still lowered as functions of their own, and
    /// report what their code does.
    pub(super) fn lower_one_branch(
        &mut self,
        result_kinds: &[sem::ValueKind],
        live: &sem::Expr,
        dead: &sem::Expr,
    ) -> Result<Vec<Value>, LowerError> {
        let mut dropped = Vec::new();
        facts::for_each_site(dead, &mut |site| dropped.push(site));
        for site in dropped {
            self.record(site, CheckCodegen::Elided);
        }
        let values = self.lower_results_expr(live)?;
        let results = self
            .value_kinds(result_kinds)?
            .into_iter()
            .map(|kind| self.alloc(kind))
            .collect::<Vec<_>>();
        if values.len() != results.len() {
            return Err(invalid_semantic("if branch result arities differ"));
        }
        let reachable = values.iter().all(|value| value.reachable);
        if reachable {
            self.move_results(&results, &values, live.span())?;
        } else {
            // As after an `if` neither of whose branches continues: code
            // after it starts at a label nothing jumps to.
            let join_label = self.alloc_label();
            self.instructions.push(Instr::Label { label: join_label });
        }
        Ok(results
            .into_iter()
            .map(|result| Value {
                reachable,
                ..result
            })
            .collect())
    }

    /// Reads `constant`, kept in a cell: one host call answers whether the
    /// cell holds the value, and gives it. The first read in a run claims
    /// the cell, calls the initializer and stores its value. A claim whose
    /// initializer exits another way, unwinding or exiting to a block, is
    /// given up on the way out, so a later read runs it again. A claim on a
    /// cell whose initializer is still running means the initializer reads
    /// its own constant: the read signals a `<constant-cycle-error>` naming
    /// the constant and this code's definition, and a `use-value` restart
    /// can supply the constant's value.
    pub(super) fn read_constant_cell(
        &mut self,
        constant: &sem::Constant,
        initializer: FunctionId,
        kind: ValueKind,
        span: Span,
    ) -> Result<Value, LowerError> {
        let key = constant.definition.raw();
        let ready = self.alloc(ValueKind::Bool);
        let result = self.alloc(kind);
        let held_label = self.alloc_label();
        let empty_label = self.alloc_label();
        let init_label = self.alloc_label();
        let cycle_label = self.alloc_label();
        let unwind_label = self.alloc_label();
        let join_label = self.alloc_label();
        // The host cannot make a placeholder callable, so a callable is
        // read once the cell says it holds one.
        let callable = matches!(kind, ValueKind::Closure(_));
        self.instructions.push(Instr::ConstantRead {
            ready: ready.reg,
            value: (!callable).then_some(result.reg),
            key,
            span,
        });
        self.instructions.push(Instr::Branch {
            cond: ready.reg,
            then_label: held_label,
            else_label: empty_label,
            span,
        });

        self.instructions.push(Instr::Label { label: empty_label });
        let claimed = self.alloc(ValueKind::Bool);
        self.instructions.push(Instr::ConstantClaim {
            dst: claimed.reg,
            key,
            span,
        });
        self.instructions.push(Instr::Branch {
            cond: claimed.reg,
            then_label: init_label,
            else_label: cycle_label,
            span,
        });

        self.instructions.push(Instr::Label { label: init_label });
        self.enter_region(
            vec![Catch::All {
                target: unwind_label,
            }],
            span,
        );
        let value = self.alloc(kind);
        self.instructions.push(Instr::Call {
            dsts: vec![value.reg],
            callee: initializer,
            args: Vec::new(),
            span,
        });
        self.instructions.push(Instr::LeaveRegion);
        self.instructions.push(Instr::ConstantSet {
            key,
            value: value.reg,
            span,
        });
        self.instructions.push(Instr::Move {
            dst: result.reg,
            src: value.reg,
            span,
        });
        self.instructions.push(Instr::Jump {
            label: join_label,
            span,
        });

        let unwound = self.alloc(ValueKind::Exn);
        self.instructions.push(Instr::CatchTarget {
            label: unwind_label,
            params: vec![unwound.reg],
        });
        self.instructions.push(Instr::ConstantAbandon { key, span });
        self.instructions.push(Instr::Rethrow {
            exception: unwound.reg,
            span,
        });

        self.instructions.push(Instr::Label { label: cycle_label });
        let resumed = self.signal_constant_cycle(constant, kind, span)?;
        self.instructions.push(Instr::Move {
            dst: result.reg,
            src: resumed.reg,
            span,
        });
        self.instructions.push(Instr::Jump {
            label: join_label,
            span,
        });

        self.instructions.push(Instr::Label { label: held_label });
        if callable {
            self.instructions.push(Instr::ConstantGet {
                dst: result.reg,
                key,
                span,
            });
        }
        self.instructions.push(Instr::Jump {
            label: join_label,
            span,
        });
        self.instructions.push(Instr::Label { label: join_label });
        Ok(result)
    }

    /// Signals the `<constant-cycle-error>` for `constant`, read by this
    /// code's definition while its initializer runs, and returns the value
    /// a `use-value` restart resumes it with.
    pub(super) fn signal_constant_cycle(
        &mut self,
        constant: &sem::Constant,
        kind: ValueKind,
        span: Span,
    ) -> Result<Value, LowerError> {
        let class = self
            .module
            .condition_class(sem::ConditionClass::ConstantCycleError)
            .ok_or_else(|| invalid_semantic("<constant-cycle-error> is missing"))?;
        let string = builtin_class(self.module, sem::BuiltinValueClass::String)
            .ok_or_else(|| invalid_semantic("<string> is missing"))?;
        let reader = self
            .owner
            .and_then(|owner| definition_source_name(self.module, owner))
            .unwrap_or_else(|| String::from("?"));
        let mut fields = [Reg(0); 3];
        for (slot, text) in [
            (ConstantCycleErrorSlot::Constant, constant.name.clone()),
            (ConstantCycleErrorSlot::Reader, reader),
            (
                ConstantCycleErrorSlot::Code,
                String::from(CONSTANT_CYCLE_CODE),
            ),
        ] {
            let field = self.alloc(ValueKind::Object(Some(string)));
            self.instructions.push(Instr::StringLiteral {
                dst: field.reg,
                value: text,
                class: string,
                span,
            });
            fields[slot.index()] = field.reg;
        }
        let condition = self.alloc(ValueKind::Object(Some(class)));
        self.instructions.push(Instr::MakeObject {
            dst: condition.reg,
            class,
            fields: fields.to_vec(),
            span,
        });
        let resumed = self.alloc(kind);
        self.instructions.push(Instr::Signal {
            dsts: vec![resumed.reg],
            condition: condition.reg,
            span,
        });
        self.check_resumed_scalar(resumed, span)
    }
}
