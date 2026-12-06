//! Callable thunks, adapters, shapes, and indirect/keyword call lowering.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use execution_tape::program::Reg;

use crate::identity::DefinitionId;
use crate::sem;
use crate::syntax::Span;
use crate::typing;
use interloko_model::condition::TypeErrorKind;

use super::*;

impl<'module> Lowering<'module> {
    /// Lowers the closure body shared by exit procedures of one signature:
    /// check the exit point is live, then throw the values to its block.
    pub(super) fn lower_exit_thunk(&self, thunk: &ExitThunk) -> Result<Function, LowerError> {
        let kinds = self.value_kinds(&thunk.kinds)?;
        let env = register_at(0);
        let values = (0..kinds.len())
            .map(|index| register_at(index + 1))
            .collect::<Vec<_>>();
        let token = register_at(kinds.len() + 1);
        let mut params = vec![Param {
            source: None,
            name: "$env".into(),
            kind: ValueKind::Aggregate,
            reg: env,
        }];
        params.extend(
            kinds
                .iter()
                .zip(&values)
                .enumerate()
                .map(|(index, (kind, reg))| Param {
                    source: None,
                    name: format!("value{index}"),
                    kind: *kind,
                    reg: *reg,
                }),
        );
        let mut register_kinds = vec![ValueKind::Aggregate];
        register_kinds.extend(kinds.iter().copied());
        register_kinds.push(ValueKind::U64);
        let span = Span::new(0, 0);
        // An exit procedure is a first-class callable, so whoever invokes it
        // may not know the block's result classes.
        let mut checks = Vec::new();
        let mut next_label = 0;
        let mut payload = vec![token];
        // Exit thunks are shared by every block with the same result kinds,
        // so their checks belong to no one body's sites and always stay.
        let name = format!("exit#{}", thunk.signature.0);
        for (index, (value, kind)) in values.iter().zip(&kinds).enumerate() {
            let Some(target) = entry_target(*kind) else {
                payload.push(*value);
                continue;
            };
            let mut code = CodeBuffer {
                register_kinds: &mut register_kinds,
                next_label: &mut next_label,
                instructions: &mut checks,
            };
            payload.push(entry_check(
                &mut code,
                target,
                *value,
                *kind,
                entry_site_name(&name, index),
                span,
            ));
        }
        Ok(Function {
            id: thunk.function,
            name,
            kind: FunctionKind::ExitThunk {
                signature: thunk.signature,
            },
            params,
            ret: kinds.first().copied().unwrap_or(ValueKind::Any),
            rets: kinds,
            register_kinds,
            locals: Vec::new(),
            instructions: [
                Instr::CaptureGet {
                    dst: token,
                    env,
                    index: 0,
                    kind: ValueKind::U64,
                    span,
                },
                Instr::CheckExit { token, span },
            ]
            .into_iter()
            .chain(checks)
            .chain([Instr::Throw {
                tag: ControlTag::Exit(thunk.signature),
                payload,
                span,
            }])
            .collect(),
            span,
        })
    }

    /// Lowers the boxed entry of the exit procedures of one signature:
    /// [`Self::lower_exit_thunk`] for arguments that arrive boxed, each
    /// checked and unboxed to the block's kind.
    pub(super) fn lower_exit_boxed_thunk(&self, thunk: &ExitThunk) -> Result<Function, LowerError> {
        let kinds = self.value_kinds(&thunk.kinds)?;
        let span = Span::new(0, 0);
        let mut body = BodyLowering::new(self.module, &self.ids, &[]);
        let env = body.push_param("$env", ValueKind::Aggregate);
        let wires = kinds
            .iter()
            .enumerate()
            .map(|(index, _)| body.push_param(&format!("value{index}"), BOXED_WIRE))
            .collect::<Vec<_>>();
        let token = body.alloc(ValueKind::U64);
        body.instructions.extend([
            Instr::CaptureGet {
                dst: token.reg,
                env: env.reg,
                index: 0,
                kind: ValueKind::U64,
                span,
            },
            Instr::CheckExit {
                token: token.reg,
                span,
            },
        ]);
        // An exit procedure is a first-class callable, so whoever invokes it
        // may not know the block's result kinds. Exit thunks are shared by
        // every block with the same result kinds, so their checks belong to
        // no one body's sites and always stay.
        let name = format!("exit#{}", thunk.signature.0);
        let mut payload = vec![token.reg];
        for (index, (wire, kind)) in wires.into_iter().zip(&kinds).enumerate() {
            let site = entry_site_name(&name, index);
            payload.push(body.unwire(wire, *kind, None, &site, span)?.reg);
        }
        body.instructions.push(Instr::Throw {
            tag: ControlTag::Exit(thunk.signature),
            payload,
            span,
        });
        let rets = vec![BOXED_WIRE; kinds.len()];
        Ok(Function {
            id: thunk.boxed,
            name: format!("{name}#boxed"),
            kind: FunctionKind::BoxedEntry {
                typed: thunk.function,
            },
            params: body.params,
            ret: rets.first().copied().unwrap_or(ValueKind::Any),
            rets,
            register_kinds: body.register_kinds,
            locals: Vec::new(),
            instructions: body.instructions,
            span,
        })
    }

    pub(super) fn function_thunk(
        &self,
        function: &sem::Function,
    ) -> Result<KnownCallableThunk, LowerError> {
        let id = self
            .ids
            .function_closure_thunks
            .get(function.id.0 as usize)
            .copied()
            .flatten()
            .ok_or_else(|| invalid_semantic("function closure thunk id is out of range"))?;
        let sig = self
            .ids
            .function_sigs
            .get(function.id.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("function signature id is out of range"))?;
        let mut call_params = function
            .param_kinds
            .iter()
            .copied()
            .map(value_kind)
            .collect::<Result<Vec<_>, _>>()?;
        let required = call_params.len().saturating_sub(function.keywords.len());
        let keywords = function
            .keywords
            .iter()
            .enumerate()
            .map(|(index, keyword)| {
                // A typed callable keyword is taken at its signature, which
                // its check adapts an untyped callable to.
                let kind = match function
                    .param_callable_sigs
                    .get(required + index)
                    .and_then(Option::as_ref)
                {
                    Some(signature) => {
                        ValueKind::Closure(Some(sem_callable_signature_id(&self.ids, signature)?))
                    }
                    None => call_params[required + index],
                };
                Ok(KnownKeyword {
                    name: keyword.name.clone(),
                    kind,
                    range: function
                        .param_ranges
                        .get(required + index)
                        .copied()
                        .flatten(),
                    default: keyword.default,
                })
            })
            .collect::<Result<Vec<_>, LowerError>>()?;
        for param in &mut call_params[required..] {
            *param = ValueKind::Any;
        }
        let sites = function
            .params
            .iter()
            .map(|param| {
                function
                    .entry_checks
                    .iter()
                    .find(|check| check.param == *param)
                    .map(|check| check.site)
            })
            .collect();
        Ok(KnownCallableThunk {
            id,
            name: format!("{}#closure", function.name),
            callable: sem::KnownCallable::DirectFunction(function.id),
            target: self.lower_function_id(function.id)?,
            sig,
            call_params,
            param_ranges: function.param_ranges.clone(),
            entry_sites: Some((function.definition, sites)),
            rets: self.value_kinds(&function.result_kinds)?,
            keywords,
            rest: function.rest,
            span: function.span,
        })
    }

    pub(super) fn generic_thunk(
        &self,
        generic: &sem::GenericFunction,
    ) -> Result<KnownCallableThunk, LowerError> {
        let id = self
            .ids
            .generic_closure_thunks
            .get(generic.id.0 as usize)
            .copied()
            .flatten()
            .ok_or_else(|| invalid_semantic("generic closure thunk id is out of range"))?;
        let sig = self
            .ids
            .generic_sigs
            .get(generic.id.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("generic signature id is out of range"))?;
        let required = generic.arity.saturating_sub(generic.keywords.len());
        let keywords = generic
            .keywords
            .iter()
            .enumerate()
            .map(|(index, keyword)| {
                Ok(KnownKeyword {
                    name: keyword.name.clone(),
                    kind: value_kind(
                        generic
                            .param_kinds
                            .get(required + index)
                            .copied()
                            .flatten()
                            .unwrap_or(sem::ValueKind::Any),
                    )?,
                    range: generic
                        .param_ranges
                        .get(required + index)
                        .copied()
                        .flatten(),
                    default: keyword.default,
                })
            })
            .collect::<Result<Vec<_>, LowerError>>()?;
        Ok(KnownCallableThunk {
            id,
            name: format!("{}#closure", generic.name),
            callable: sem::KnownCallable::GenericFunction(generic.id),
            target: self.lower_generic_id(generic.id)?,
            sig,
            call_params: (0..generic.arity)
                .map(|index| {
                    if index < required {
                        dispatcher_param_kind(self.module, generic, index)
                    } else {
                        ValueKind::Any
                    }
                })
                .collect(),
            param_ranges: generic.param_ranges.clone(),
            entry_sites: None,
            rets: self.value_kinds(&generic.result_kinds)?,
            keywords,
            rest: false,
            span: generic.span,
        })
    }

    pub(super) fn lower_function_closure_thunk(
        &self,
        function: &sem::Function,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        self.lower_known_callable_thunk(&self.function_thunk(function)?, checks)
    }

    pub(super) fn lower_function_boxed_thunk(
        &self,
        function: &sem::Function,
        boxed: FunctionId,
    ) -> Result<Function, LowerError> {
        self.lower_known_callable_boxed_thunk(&self.function_thunk(function)?, boxed, false)
    }

    pub(super) fn lower_generic_closure_thunk(
        &self,
        generic: &sem::GenericFunction,
    ) -> Result<Function, LowerError> {
        self.lower_known_callable_thunk(&self.generic_thunk(generic)?, &mut Vec::new())
    }

    pub(super) fn lower_generic_boxed_thunk(
        &self,
        generic: &sem::GenericFunction,
        boxed: FunctionId,
    ) -> Result<Function, LowerError> {
        self.lower_known_callable_boxed_thunk(&self.generic_thunk(generic)?, boxed, false)
    }

    /// Lowers the typed entry of the callable values of a function or
    /// generic: it takes the arguments at the target's own kinds,
    /// checks the parameter types the target relies on that a typed
    /// caller's register types do not establish, and calls the target.
    pub(super) fn lower_known_callable_thunk(
        &self,
        spec: &KnownCallableThunk,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        if !spec.keywords.is_empty() {
            return self.lower_keyword_thunk(spec, checks);
        }
        let mut params = Vec::with_capacity(spec.call_params.len() + 1);
        params.push(Param {
            source: None,
            name: "$env".into(),
            kind: ValueKind::Aggregate,
            reg: register_at(0),
        });
        params.extend(
            spec.call_params
                .iter()
                .copied()
                .enumerate()
                .map(|(index, kind)| Param {
                    source: None,
                    name: format!("arg{index}"),
                    kind,
                    reg: register_at(index + 1),
                }),
        );
        let mut call_args = (0..spec.call_params.len())
            .map(|index| register_at(index + 1))
            .collect::<Vec<_>>();
        let results = spec
            .rets
            .iter()
            .enumerate()
            .map(|(index, _)| register_at(spec.call_params.len() + 1 + index))
            .collect::<Vec<_>>();
        let ret = spec.rets.first().copied().unwrap_or(ValueKind::Any);
        let mut register_kinds = params
            .iter()
            .map(|param| param.kind)
            .chain(spec.rets.iter().copied())
            .collect::<Vec<_>>();
        // The thunk is the callable's indirect entry, so it checks the
        // parameter types its target relies on, unless typing proved one.
        // A generic's dispatch already checks every argument's class, but
        // not a limited parameter's range, which its sends check.
        let mut instructions = Vec::new();
        let mut next_label = 0;
        let sends = matches!(spec.callable, sem::KnownCallable::GenericFunction(_));
        for (index, (arg, kind)) in call_args.iter_mut().zip(&spec.call_params).enumerate() {
            let target = match spec.param_ranges.get(index).copied().flatten() {
                Some(range) if *kind == ValueKind::I64 => sem::EntryTarget::Range(range),
                _ if sends => continue,
                _ => match entry_target(*kind) {
                    Some(target) => target,
                    None => continue,
                },
            };
            if let Some((owner, sites)) = &spec.entry_sites
                && let Some(site) = sites.get(index).copied().flatten()
                && self
                    .facts
                    .decision(Some(*owner), site)
                    .is_some_and(|decision| decision.verdict == typing::TypingVerdict::Proved)
            {
                checks.push(CheckCodegenRecord {
                    owner: *owner,
                    site,
                    codegen: CheckCodegen::Elided,
                });
                continue;
            }
            let site = match &spec.entry_sites {
                Some((owner, sites)) => {
                    check_site_name(Some(*owner), sites.get(index).copied().flatten(), spec.span)
                }
                None => entry_site_name(&spec.name, index),
            };
            let mut code = CodeBuffer {
                register_kinds: &mut register_kinds,
                next_label: &mut next_label,
                instructions: &mut instructions,
            };
            *arg = entry_check(&mut code, target, *arg, *kind, site, spec.span);
        }
        let call = match spec.callable {
            // A first-class generic sends like a call site.
            sem::KnownCallable::GenericFunction(generic) => {
                let callee = register_at(register_kinds.len());
                register_kinds.push(ValueKind::Function(None));
                vec![
                    Instr::SelectMethod {
                        dst: callee,
                        generic,
                        args: call_args.clone(),
                        span: spec.span,
                    },
                    Instr::CallIndirect {
                        dsts: results.clone(),
                        callee,
                        args: call_args,
                        arg_kinds: spec.call_params.clone(),
                        rets: spec.rets.clone(),
                        span: spec.span,
                    },
                ]
            }
            _ => vec![Instr::Call {
                dsts: results.clone(),
                callee: spec.target,
                args: call_args,
                span: spec.span,
            }],
        };
        instructions.extend(call);
        instructions.push(Instr::Return {
            values: results,
            span: spec.span,
        });
        Ok(Function {
            id: spec.id,
            name: spec.name.clone(),
            kind: FunctionKind::CallableThunk {
                callable: spec.callable,
            },
            register_kinds,
            params,
            ret,
            rets: spec.rets.clone(),
            locals: Vec::new(),
            instructions,
            span: spec.span,
        })
    }

    /// Lowers the typed entry of the callable values of a function or
    /// generic that takes keywords. It takes the required arguments at the
    /// target's kinds, checked as [`Self::lower_known_callable_thunk`]
    /// checks them, and each keyword boxed: the keyword-absent marker
    /// ([`RuntimeOp::KeywordAbsent`]) takes the keyword's default, from its
    /// default function called with the required arguments and the
    /// keywords before it, in declaration order, or `$unsupplied` for a
    /// keyword without one, and any other value, `$unsupplied` included,
    /// is checked and unboxed to the keyword's kind.
    /// Then it calls, or sends to, the target with every argument.
    pub(super) fn lower_keyword_thunk(
        &self,
        spec: &KnownCallableThunk,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        let span = spec.span;
        let mut body = BodyLowering::new(self.module, &self.ids, &[]);
        let _env = body.push_param("$env", ValueKind::Aggregate);
        let required = spec.call_params.len().saturating_sub(spec.keywords.len());
        // Every parameter first, so they are the function's first registers.
        let params = spec.call_params[..required]
            .iter()
            .enumerate()
            .map(|(index, kind)| body.push_param(&format!("arg{index}"), *kind))
            .collect::<Vec<_>>();
        let boxed = spec
            .keywords
            .iter()
            .enumerate()
            .map(|(index, keyword)| {
                body.push_param(&format!("{}#{index}", keyword.name), ValueKind::Any)
            })
            .collect::<Vec<_>>();
        // A check typing proved is dropped, as the plain typed entry drops
        // it; the others are named by their typing sites.
        let site_of = |index: usize| -> (Option<(DefinitionId, sem::SiteId)>, String) {
            match &spec.entry_sites {
                Some((owner, sites)) => {
                    let site = sites.get(index).copied().flatten();
                    (
                        site.map(|site| (*owner, site)),
                        check_site_name(Some(*owner), site, span),
                    )
                }
                None => (None, entry_site_name(&spec.name, index)),
            }
        };
        let proved = |site: Option<(DefinitionId, sem::SiteId)>| {
            site.is_some_and(|(owner, site)| {
                self.facts
                    .decision(Some(owner), site)
                    .is_some_and(|decision| decision.verdict == typing::TypingVerdict::Proved)
            })
        };
        let mut args = Vec::with_capacity(spec.call_params.len());
        let sends = matches!(spec.callable, sem::KnownCallable::GenericFunction(_));
        for (index, (param, kind)) in params.into_iter().zip(&spec.call_params).enumerate() {
            let target = match spec.param_ranges.get(index).copied().flatten() {
                Some(range) if *kind == ValueKind::I64 => Some(sem::EntryTarget::Range(range)),
                _ if sends => None,
                _ => entry_target(*kind),
            };
            let Some(target) = target else {
                args.push(param);
                continue;
            };
            let (site, name) = site_of(index);
            if proved(site) {
                if let Some((owner, site)) = site {
                    checks.push(CheckCodegenRecord {
                        owner,
                        site,
                        codegen: CheckCodegen::Elided,
                    });
                }
                args.push(param);
                continue;
            }
            let checked = entry_check(&mut body.code(), target, param.reg, *kind, name, span);
            body.next_reg = register_at(body.register_kinds.len());
            args.push(Value {
                reg: checked,
                ..param
            });
        }
        for (index, (keyword, value)) in spec.keywords.iter().zip(boxed).enumerate() {
            let result = body.alloc(keyword.kind);
            let is_absent = body.alloc(ValueKind::Bool);
            let (absent, given, join) =
                (body.alloc_label(), body.alloc_label(), body.alloc_label());
            body.instructions.extend([
                Instr::RuntimeCall {
                    dst: is_absent.reg,
                    op: RuntimeOp::IsKeywordAbsent,
                    args: vec![value.reg],
                    kind: ValueKind::Bool,
                    span,
                },
                Instr::Branch {
                    cond: is_absent.reg,
                    then_label: absent,
                    else_label: given,
                    span,
                },
                Instr::Label { label: given },
            ]);
            let (_, site) = site_of(required + index);
            let checked = body.unwire(value, keyword.kind, keyword.range, &site, span)?;
            body.instructions.extend([
                Instr::Move {
                    dst: result.reg,
                    src: checked.reg,
                    span,
                },
                Instr::Jump { label: join, span },
                Instr::Label { label: absent },
            ]);
            let default = match keyword.default {
                Some(function) => {
                    let callee = self
                        .module
                        .functions
                        .get(function.0 as usize)
                        .ok_or_else(|| invalid_semantic("keyword default id is out of range"))?;
                    let mut default_args = Vec::with_capacity(callee.param_kinds.len());
                    for (arg, kind) in args.iter().zip(&callee.param_kinds) {
                        let kind = self.value_kind(*kind)?;
                        default_args.push(body.coerce_value(*arg, kind, span)?.reg);
                    }
                    let default = body.alloc(
                        self.value_kind(
                            callee
                                .result_kinds
                                .first()
                                .copied()
                                .unwrap_or(sem::ValueKind::Any),
                        )?,
                    );
                    body.instructions.push(Instr::Call {
                        dsts: vec![default.reg],
                        callee: self.lower_function_id(function)?,
                        args: default_args,
                        span,
                    });
                    match keyword.kind {
                        // The default returns an untyped callable, which
                        // enters the keyword's signature here.
                        ValueKind::Closure(Some(sig)) if default.kind != keyword.kind => {
                            body.adapt(default, sig, span)?
                        }
                        kind => body.coerce_value(default, kind, span)?,
                    }
                }
                // A keyword without a default is an `<object>`, which takes
                // `$unsupplied`.
                None => {
                    let unsupplied = body.alloc(ValueKind::Any);
                    body.instructions.push(Instr::RuntimeCall {
                        dst: unsupplied.reg,
                        op: RuntimeOp::Unsupplied,
                        args: Vec::new(),
                        kind: ValueKind::Any,
                        span,
                    });
                    body.coerce_value(unsupplied, keyword.kind, span)?
                }
            };
            body.instructions.extend([
                Instr::Move {
                    dst: result.reg,
                    src: default.reg,
                    span,
                },
                Instr::Jump { label: join, span },
                Instr::Label { label: join },
            ]);
            args.push(result);
        }
        let results = spec
            .rets
            .iter()
            .map(|kind| body.alloc(*kind))
            .collect::<Vec<_>>();
        let dsts = results.iter().map(|result| result.reg).collect::<Vec<_>>();
        match spec.callable {
            sem::KnownCallable::GenericFunction(generic) => {
                let generic = self
                    .module
                    .generics
                    .get(generic.0 as usize)
                    .ok_or_else(|| invalid_semantic("generic id is out of range"))?;
                let mut sent = Vec::with_capacity(args.len());
                for (index, arg) in args.into_iter().enumerate() {
                    let kind = dispatcher_param_kind(self.module, generic, index);
                    sent.push(body.coerce_value(arg, kind, span)?);
                }
                body.send(generic, sent, dsts, span, None)?;
            }
            _ => body.instructions.push(Instr::Call {
                dsts,
                callee: spec.target,
                args: args.iter().map(|arg| arg.reg).collect(),
                span,
            }),
        }
        body.instructions.push(Instr::Return {
            values: results.iter().map(|result| result.reg).collect(),
            span,
        });
        Ok(Function {
            id: spec.id,
            name: spec.name.clone(),
            kind: FunctionKind::CallableThunk {
                callable: spec.callable,
            },
            register_kinds: body.register_kinds,
            params: body.params,
            ret: spec.rets.first().copied().unwrap_or(ValueKind::Any),
            rets: spec.rets.clone(),
            locals: Vec::new(),
            instructions: body.instructions,
            span,
        })
    }

    /// Lowers the boxed entry of the callable values of a function or
    /// generic: under the boxed callable ABI ([`BOXED_WIRE`]),
    /// it checks and unboxes each argument as the target takes it
    /// ([`BodyLowering::unwire`]), adapting a typed callable to its
    /// signature, calls the target, and boxes the results.
    ///
    /// A generic's dispatch already checks the class of an argument it
    /// dispatches on, and its methods those of the runtime objects they
    /// take, so an argument the dispatcher takes as a runtime object stays
    /// boxed for [`BodyLowering::send`], which signals
    /// `<no-applicable-method>` when the box holds no object, as a send
    /// does.
    ///
    /// For a target that takes keywords, the boxed entry passes none, so
    /// the typed entry fills every default; `keyword_entry` lowers instead
    /// the entry such a value holds in its typed entry's place, which also
    /// takes a keyword tail and reads the keywords from it by name.
    pub(super) fn lower_known_callable_boxed_thunk(
        &self,
        spec: &KnownCallableThunk,
        id: FunctionId,
        keyword_entry: bool,
    ) -> Result<Function, LowerError> {
        let mut body = BodyLowering::new(self.module, &self.ids, &[]);
        let mut call_params = self.adapted_params(&spec.call_params, spec.sig);
        // Keywords come in the tail, not as positional wires.
        call_params.truncate(call_params.len().saturating_sub(spec.keywords.len()));
        let env = body.push_param("$env", ValueKind::Aggregate);
        // A target taking `#rest` gets every argument in one vector, and
        // its rest parameter the vector of those after the required ones.
        let (wires, rest) = if spec.rest {
            let required = call_params.len().saturating_sub(1);
            let (wires, rest) = body.push_rest_params(required, spec.rets.len(), spec.span)?;
            (wires, Some(rest))
        } else {
            let wires = call_params
                .iter()
                .enumerate()
                .map(|(index, _)| body.push_param(&format!("arg{index}"), BOXED_WIRE))
                .collect::<Vec<_>>();
            (wires, None)
        };
        let tail = keyword_entry.then(|| body.push_keyword_tail());
        let generic = match spec.callable {
            sem::KnownCallable::GenericFunction(generic) => Some(
                self.module
                    .generics
                    .get(generic.0 as usize)
                    .ok_or_else(|| invalid_semantic("generic id is out of range"))?,
            ),
            _ => None,
        };
        let mut args = Vec::with_capacity(wires.len());
        for (index, (wire, kind)) in wires.into_iter().zip(&call_params).enumerate() {
            if let Some(generic) = generic
                && match kind {
                    ValueKind::Object(None) => true,
                    ValueKind::Object(Some(_)) => generic.dispatch_params.contains(&index),
                    _ => false,
                }
            {
                args.push(wire);
                continue;
            }
            let site = match &spec.entry_sites {
                Some((owner, sites)) => {
                    check_site_name(Some(*owner), sites.get(index).copied().flatten(), spec.span)
                }
                None => entry_site_name(&spec.name, index),
            };
            let range = spec.param_ranges.get(index).copied().flatten();
            args.push(body.unwire(wire, *kind, range, &site, spec.span)?);
        }
        if let (Some(rest), Some(kind)) = (rest, call_params.last()) {
            args.push(body.coerce_value(rest, *kind, spec.span)?);
        }
        let results = spec
            .rets
            .iter()
            .map(|kind| body.alloc(*kind))
            .collect::<Vec<_>>();
        let dsts = results.iter().map(|result| result.reg).collect::<Vec<_>>();
        if spec.keywords.is_empty() {
            match generic {
                // A first-class generic sends like a call site.
                Some(generic) => body.send(generic, args, dsts, spec.span, None)?,
                None => body.instructions.push(Instr::Call {
                    dsts,
                    callee: spec.target,
                    args: args.iter().map(|arg| arg.reg).collect(),
                    span: spec.span,
                }),
            }
        } else {
            // The typed entry fills the keywords' defaults and checks them.
            let names = spec
                .keywords
                .iter()
                .map(|keyword| keyword.name.clone())
                .collect::<Vec<_>>();
            let keywords = match tail {
                Some((keyword_names, keyword_values)) => {
                    body.parse_keywords(keyword_names, keyword_values, &names, spec.span)?
                }
                None => {
                    let absent = body.alloc(ValueKind::Any);
                    body.instructions.push(Instr::RuntimeCall {
                        dst: absent.reg,
                        op: RuntimeOp::KeywordAbsent,
                        args: Vec::new(),
                        kind: ValueKind::Any,
                        span: spec.span,
                    });
                    vec![absent; names.len()]
                }
            };
            let mut call_args = vec![env.reg];
            for (index, (arg, kind)) in args.into_iter().zip(&spec.call_params).enumerate() {
                // A generic's object-handle parameter stays boxed above,
                // for dispatch; the typed entry takes the object.
                let arg = if arg.kind == BOXED_WIRE && matches!(kind, ValueKind::Object(None)) {
                    let site = entry_site_name(&spec.name, index);
                    let object = ValueKind::Object(Some(sem::OBJECT_CLASS_ID));
                    body.unwire(arg, object, None, &site, spec.span)?
                } else {
                    arg
                };
                call_args.push(body.coerce_value(arg, *kind, spec.span)?.reg);
            }
            call_args.extend(keywords.iter().map(|keyword| keyword.reg));
            body.instructions.push(Instr::Call {
                dsts,
                callee: spec.id,
                args: call_args,
                span: spec.span,
            });
        }
        let values = results
            .into_iter()
            .map(|result| body.wire_value(result, spec.span).map(|value| value.reg))
            .collect::<Result<Vec<_>, _>>()?;
        body.instructions.push(Instr::Return {
            values,
            span: spec.span,
        });
        let rets = vec![BOXED_WIRE; spec.rets.len()];
        let suffix = if keyword_entry { "keywords" } else { "boxed" };
        Ok(Function {
            id,
            name: format!("{}#{suffix}", spec.name),
            kind: FunctionKind::BoxedEntry { typed: spec.id },
            register_kinds: body.register_kinds,
            params: body.params,
            ret: rets.first().copied().unwrap_or(ValueKind::Any),
            rets,
            locals: Vec::new(),
            instructions: body.instructions,
            span: spec.span,
        })
    }

    /// `params`, with each typed callable `sig` takes in place of the
    /// untyped one, so a boxed entry adapts it.
    pub(super) fn adapted_params(
        &self,
        params: &[ValueKind],
        sig: CallableSigId,
    ) -> Vec<ValueKind> {
        let declared = self
            .ids
            .call_sigs
            .get(sig.0 as usize)
            .map_or(&[][..], |signature| signature.params.as_slice());
        params
            .iter()
            .enumerate()
            .map(|(index, kind)| match declared.get(index) {
                Some(typed @ ValueKind::Closure(Some(_))) => *typed,
                _ => *kind,
            })
            .collect()
    }

    pub(super) fn lower_closure(
        &self,
        closure: &sem::Closure,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        let owner = self
            .closure_owners
            .get(closure.id.0 as usize)
            .copied()
            .flatten();
        let mut body =
            BodyLowering::for_closure(self.module, &self.ids, closure)?.typed(self.facts, owner);
        body.check_closure_entry(closure)?;
        body.check_union_entry(&closure.entry_checks, closure.span)?;
        body.home_params(&closure.params, closure.span)?;
        let rets = self.value_kinds(&closure.result_kinds)?;
        let ret = rets.first().copied().unwrap_or(ValueKind::Any);
        // A region of its own, which catches nothing until
        // [`catch_stack_overflow`] has it catch a stack overflow, so the
        // closure's own frame signals it.
        body.instructions.push(Instr::EnterRegion {
            catches: Vec::new(),
        });
        body.lower_block(&closure.body, &rets)?;
        body.instructions.push(Instr::LeaveRegion);
        checks.append(&mut body.checks);
        Ok(Function {
            id: self.lower_closure_id(closure.id)?,
            name: format!("closure#{}", closure.id.0),
            kind: FunctionKind::Closure(closure.id),
            register_kinds: body.register_kinds,
            params: body.params,
            ret,
            rets,
            locals: body.locals,
            instructions: body.instructions,
            span: closure.span,
        })
    }

    /// Lowers the boxed entry of a closure's callable values: under the
    /// boxed callable ABI, it checks and unboxes each argument at the
    /// closure's entry check sites ([`BodyLowering::unwire`]), adapting a
    /// typed callable to its signature, calls the closure body with the
    /// same environment, and boxes the results.
    pub(super) fn lower_closure_boxed(
        &self,
        closure: &sem::Closure,
        id: FunctionId,
    ) -> Result<Function, LowerError> {
        let owner = self
            .closure_owners
            .get(closure.id.0 as usize)
            .copied()
            .flatten();
        let typed = self.lower_closure_id(closure.id)?;
        let sig = self
            .ids
            .closure_sigs
            .get(closure.id.0 as usize)
            .and_then(|sig| self.ids.call_sigs.get(sig.0 as usize))
            .ok_or_else(|| invalid_semantic("closure signature id is out of range"))?;
        let mut body = BodyLowering::new(self.module, &self.ids, &[]).typed(self.facts, owner);
        let env = body.push_param("$env", ValueKind::Aggregate);
        // A closure taking `#rest` gets every argument in one vector, and
        // its rest parameter the vector of those after the required ones.
        let (wires, rest) = if sig.rest {
            let required = sig.params.len().saturating_sub(1);
            let (wires, rest) = body.push_rest_params(required, sig.rets.len(), closure.span)?;
            (wires, Some(rest))
        } else {
            let wires = sig
                .params
                .iter()
                .enumerate()
                .map(|(index, _)| body.push_param(&format!("arg{index}"), BOXED_WIRE))
                .collect::<Vec<_>>();
            (wires, None)
        };
        let mut args = vec![env.reg];
        for (index, (wire, kind)) in wires.into_iter().zip(&sig.params).enumerate() {
            let site = closure
                .params
                .get(index)
                .and_then(|param| {
                    closure
                        .entry_checks
                        .iter()
                        .find(|check| check.param == *param)
                })
                .map(|check| check.site);
            let name = match (owner, site) {
                (Some(_), Some(_)) => check_site_name(owner, site, closure.span),
                _ => entry_site_name(&format!("closure#{}", closure.id.0), index),
            };
            let range = closure.param_ranges.get(index).copied().flatten();
            args.push(body.unwire(wire, *kind, range, &name, closure.span)?.reg);
        }
        if let (Some(rest), Some(kind)) = (rest, sig.params.last()) {
            args.push(body.coerce_value(rest, *kind, closure.span)?.reg);
        }
        let results = sig
            .rets
            .iter()
            .map(|kind| body.alloc(*kind))
            .collect::<Vec<_>>();
        body.instructions.push(Instr::Call {
            dsts: results.iter().map(|result| result.reg).collect(),
            callee: typed,
            args,
            span: closure.span,
        });
        let values = results
            .into_iter()
            .map(|result| body.wire_value(result, closure.span).map(|value| value.reg))
            .collect::<Result<Vec<_>, _>>()?;
        body.instructions.push(Instr::Return {
            values,
            span: closure.span,
        });
        let rets = vec![BOXED_WIRE; sig.rets.len()];
        Ok(Function {
            id,
            name: format!("closure#{}#boxed", closure.id.0),
            kind: FunctionKind::BoxedEntry { typed },
            register_kinds: body.register_kinds,
            params: body.params,
            ret: rets.first().copied().unwrap_or(ValueKind::Any),
            rets,
            locals: Vec::new(),
            instructions: body.instructions,
            span: closure.span,
        })
    }

    /// Lowers the adapter that gives a callable value from untyped code the
    /// typed entry `signature` promises ([`BodyLowering::adapt`]): it boxes
    /// the arguments, calls the value's boxed entry, which its environment
    /// holds with the value's shape, keeps the results the signature
    /// declares, and checks and unboxes each to the signature's kind,
    /// adapting a typed callable result in turn. A result of another kind
    /// signals `type-error.entry` at `entry:<adapter>:<index>`; a class
    /// result is only checked to be an object, as callers cast it.
    pub(super) fn lower_adapter(
        &self,
        signature: CallableSigId,
        id: FunctionId,
    ) -> Result<Function, LowerError> {
        let sig = self
            .ids
            .call_sigs
            .get(signature.0 as usize)
            .ok_or_else(|| invalid_semantic("adapter signature id is out of range"))?;
        if !sig.keywords.is_empty() {
            return self.lower_keyword_adapter(signature, id);
        }
        let span = Span::new(0, 0);
        let name = signature_label(self.module, &self.ids.call_sigs, signature);
        let mut body = BodyLowering::new(self.module, &self.ids, &[]);
        let env = body.push_param("$env", ValueKind::Aggregate);
        let params = sig
            .params
            .iter()
            .enumerate()
            .map(|(index, kind)| body.push_param(&format!("arg{index}"), *kind))
            .collect::<Vec<_>>();
        let [boxed, shape] = [(0, ValueKind::Entry), (1, ValueKind::U64)].map(|(index, kind)| {
            let part = body.alloc(kind);
            body.instructions.push(Instr::CaptureGet {
                dst: part.reg,
                env: env.reg,
                index,
                kind,
                span,
            });
            part
        });
        let wired = params
            .into_iter()
            .map(|param| body.wire_value(param, span))
            .collect::<Result<Vec<_>, _>>()?;
        let results = sig
            .rets
            .iter()
            .map(|_| body.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        body.call_boxed_entry((boxed, shape, None), &wired, &results, span)?;
        // A class result need only be an object here: typed callers cast
        // the class results they rely on themselves, at sites typing
        // classifies.
        let mut values = Vec::with_capacity(results.len());
        for (index, (result, kind)) in results.into_iter().zip(&sig.rets).enumerate() {
            let site = entry_site_name(&name, index);
            let kind = match kind {
                ValueKind::Object(Some(_)) => ValueKind::Object(Some(sem::OBJECT_CLASS_ID)),
                kind => *kind,
            };
            values.push(body.unwire(result, kind, None, &site, span)?.reg);
        }
        body.instructions.push(Instr::Return { values, span });
        Ok(Function {
            id,
            name,
            kind: FunctionKind::Adapter { signature },
            register_kinds: body.register_kinds,
            params: body.params,
            ret: sig.rets.first().copied().unwrap_or(ValueKind::Any),
            rets: sig.rets.clone(),
            locals: Vec::new(),
            instructions: body.instructions,
            span,
        })
    }

    /// Lowers the adapter of a signature with keywords, which stands in for
    /// a keyword entry ([`KEYWORD_SHAPE`]): it takes the arguments boxed and
    /// a keyword tail, and returns its results boxed, for its callers check
    /// them. It passes them on to the adapted value's own keyword entry when
    /// the value takes keywords, and otherwise calls its boxed entry, after
    /// signalling for any keyword the tail passes ([`RuntimeOp::KeywordAbsent`]
    /// marks those the call did not).
    pub(super) fn lower_keyword_adapter(
        &self,
        signature: CallableSigId,
        id: FunctionId,
    ) -> Result<Function, LowerError> {
        let sig = self
            .ids
            .call_sigs
            .get(signature.0 as usize)
            .ok_or_else(|| invalid_semantic("adapter signature id is out of range"))?;
        let span = Span::new(0, 0);
        let name = signature_label(self.module, &self.ids.call_sigs, signature);
        let mut body = BodyLowering::new(self.module, &self.ids, &[]);
        let env = body.push_param("$env", ValueKind::Aggregate);
        let required = sig.params.len().saturating_sub(sig.keywords.len());
        let wired = (0..required)
            .map(|index| body.push_param(&format!("arg{index}"), BOXED_WIRE))
            .collect::<Vec<_>>();
        let (names, values) = body.push_keyword_tail();
        let [boxed, keyword_entry, shape] = [
            (0, ValueKind::Entry),
            (1, ValueKind::Entry),
            (2, ValueKind::U64),
        ]
        .map(|(index, kind)| {
            let part = body.alloc(kind);
            body.instructions.push(Instr::CaptureGet {
                dst: part.reg,
                env: env.reg,
                index,
                kind,
                span,
            });
            part
        });
        let results = sig
            .rets
            .iter()
            .map(|_| body.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        let (bit, flag, zero, none) = (
            body.alloc(ValueKind::U64),
            body.alloc(ValueKind::U64),
            body.alloc(ValueKind::U64),
            body.alloc(ValueKind::Bool),
        );
        let (with, without, join) = (body.alloc_label(), body.alloc_label(), body.alloc_label());
        body.instructions.extend([
            Instr::ConstU64 {
                dst: bit.reg,
                value: KEYWORD_SHAPE,
                span,
            },
            Instr::AndU64 {
                dst: flag.reg,
                lhs: shape.reg,
                rhs: bit.reg,
                span,
            },
            Instr::ConstU64 {
                dst: zero.reg,
                value: 0,
                span,
            },
            Instr::EqU64 {
                dst: none.reg,
                lhs: flag.reg,
                rhs: zero.reg,
                span,
            },
            Instr::Branch {
                cond: none.reg,
                then_label: without,
                else_label: with,
                span,
            },
            Instr::Label { label: with },
        ]);
        let mut args = wired.clone();
        args.extend([names, values]);
        body.call_entry_counted((keyword_entry, shape), &args, wired.len(), &results, span)?;
        body.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: without },
        ]);
        body.parse_keywords(names, values, &[], span)?;
        body.call_boxed_entry((boxed, shape, None), &wired, &results, span)?;
        body.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: join },
            Instr::Return {
                values: results.iter().map(|result| result.reg).collect(),
                span,
            },
        ]);
        let rets = vec![BOXED_WIRE; sig.rets.len()];
        Ok(Function {
            id,
            name,
            kind: FunctionKind::Adapter { signature },
            register_kinds: body.register_kinds,
            params: body.params,
            ret: rets.first().copied().unwrap_or(ValueKind::Any),
            rets,
            locals: Vec::new(),
            instructions: body.instructions,
            span,
        })
    }

    /// Lowers [`FunctionKind::CallableParts`].
    pub(super) fn lower_callable_parts(&self) -> Function {
        let span = Span::new(0, 0);
        let mut body = BodyLowering::new(self.module, &self.ids, &[]);
        let callable = body.push_param("callable", ValueKind::Closure(None));
        let parts = [ValueKind::Entry, ValueKind::Entry, ValueKind::U64]
            .into_iter()
            .enumerate()
            .map(|(index, kind)| {
                let part = body.alloc(kind);
                body.instructions.push(Instr::CaptureGet {
                    dst: part.reg,
                    env: callable.reg,
                    index,
                    kind,
                    span,
                });
                part.reg
            })
            .collect::<Vec<_>>();
        body.instructions.push(Instr::Return {
            values: parts,
            span,
        });
        Function {
            id: self.ids.callable_parts.unwrap_or(FunctionId(u32::MAX)),
            name: String::from("callable#parts"),
            kind: FunctionKind::CallableParts,
            register_kinds: body.register_kinds,
            params: body.params,
            ret: ValueKind::Entry,
            rets: vec![ValueKind::Entry, ValueKind::Entry, ValueKind::U64],
            locals: Vec::new(),
            instructions: body.instructions,
            span,
        }
    }
}

pub(super) fn known_callable_sig(
    ids: &LowerIds,
    callable: sem::KnownCallable,
) -> Result<CallableSigId, LowerError> {
    match callable {
        sem::KnownCallable::DirectFunction(function) => ids
            .function_sigs
            .get(function.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("function signature id is out of range")),
        sem::KnownCallable::GenericFunction(generic) => ids
            .generic_sigs
            .get(generic.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("generic signature id is out of range")),
    }
}

pub(super) fn collect_known_callable_uses(module: &sem::Module) -> CallableUses<'_> {
    let mut uses = CallableUses {
        classes: &module.classes,
        ..CallableUses::default()
    };
    for constant in &module.constants {
        uses.locals = &constant.locals;
        collect_known_callable_uses_in_expr(&constant.value, &mut uses);
    }
    for initializer in module
        .classes
        .iter()
        .flat_map(|class| &class.direct_slots)
        .filter_map(|slot| slot.initializer.as_ref())
    {
        uses.locals = &initializer.locals;
        collect_known_callable_uses_in_expr(&initializer.value, &mut uses);
    }
    for function in &module.functions {
        uses.locals = &function.locals;
        collect_known_callable_uses_in_block(&function.body, &mut uses);
    }
    for closure in &module.closures {
        uses.locals = &closure.locals;
        collect_known_callable_uses_in_block(&closure.body, &mut uses);
    }
    for method in &module.methods {
        uses.locals = &method.locals;
        collect_known_callable_uses_in_block(&method.body, &mut uses);
    }
    uses
}

pub(super) fn collect_known_callable_uses_in_block(block: &sem::Block, uses: &mut CallableUses) {
    block.for_each_expr(|expr| collect_known_callable_uses_in_expr(expr, uses));
}

pub(super) fn collect_known_callable_uses_in_expr(expr: &sem::Expr, uses: &mut CallableUses) {
    match expr {
        sem::Expr::KnownCallable { callable, .. } => {
            push_known_callable_use(uses, *callable);
        }
        sem::Expr::VectorLiteral { elements, .. }
        | sem::Expr::Values {
            values: elements, ..
        }
        | sem::Expr::IntrinsicCall { args: elements, .. }
        | sem::Expr::HostCall { args: elements, .. }
        | sem::Expr::DirectCall { args: elements, .. }
        | sem::Expr::GenericCall { args: elements, .. } => {
            for element in elements {
                collect_known_callable_uses_in_expr(element, uses);
            }
        }
        sem::Expr::Closure { captures, .. } => {
            for capture in captures {
                if let sem::ValueKind::KnownCallable(callable) = capture.kind {
                    push_known_callable_use(uses, callable);
                }
            }
        }
        sem::Expr::CallableCall { callable, args, .. } => {
            collect_known_callable_uses_in_expr(callable, uses);
            for arg in args {
                collect_known_callable_uses_in_expr(arg, uses);
            }
        }
        sem::Expr::Signal { condition, .. }
        | sem::Expr::ClassOf {
            object: condition, ..
        }
        | sem::Expr::InstanceOf {
            value: condition, ..
        }
        | sem::Expr::InstanceOfLimited {
            value: condition, ..
        }
        | sem::Expr::Cast {
            value: condition, ..
        }
        | sem::Expr::CheckUnion {
            value: condition, ..
        } => {
            collect_known_callable_uses_in_expr(condition, uses);
        }
        sem::Expr::MakeObject { class, fields, .. } => {
            collect_known_callable_uses_in_expr(class, uses);
            for field in fields {
                collect_known_callable_uses_in_expr(&field.value, uses);
            }
        }
        sem::Expr::MakeRuntimeClass {
            class,
            init_args,
            candidates,
            ..
        } => {
            collect_known_callable_uses_in_expr(class, uses);
            for arg in init_args {
                collect_known_callable_uses_in_expr(&arg.value, uses);
            }
            for field in candidates.iter().flat_map(|candidate| &candidate.defaults) {
                collect_known_callable_uses_in_expr(&field.value, uses);
            }
        }
        sem::Expr::AccessorCall { receiver, .. } => {
            collect_known_callable_uses_in_expr(receiver, uses);
        }
        sem::Expr::SlotWrite {
            receiver, value, ..
        } => {
            collect_known_callable_uses_in_expr(receiver, uses);
            collect_known_callable_uses_in_expr(value, uses);
        }
        sem::Expr::AssignLocal { value, .. } | sem::Expr::AssignCapture { value, .. } => {
            collect_known_callable_uses_in_expr(value, uses);
        }
        sem::Expr::Loop { test, body, .. } => {
            collect_known_callable_uses_in_expr(test, uses);
            collect_known_callable_uses_in_block(body, uses);
        }
        sem::Expr::Negate { value, .. }
        | sem::Expr::Convert { value, .. }
        | sem::Expr::CheckRange { value, .. } => {
            collect_known_callable_uses_in_expr(value, uses);
        }
        sem::Expr::FloatCall { args, .. } => {
            for arg in args {
                collect_known_callable_uses_in_expr(arg, uses);
            }
        }
        sem::Expr::Binary { lhs, rhs, .. }
        | sem::Expr::Compare { lhs, rhs, .. }
        | sem::Expr::MixedCompare { lhs, rhs, .. }
        | sem::Expr::ValueEqual { lhs, rhs, .. }
        | sem::Expr::Identical { lhs, rhs, .. } => {
            collect_known_callable_uses_in_expr(lhs, uses);
            collect_known_callable_uses_in_expr(rhs, uses);
        }
        sem::Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            collect_known_callable_uses_in_expr(condition, uses);
            collect_known_callable_uses_in_expr(then_branch, uses);
            collect_known_callable_uses_in_expr(else_branch, uses);
        }
        sem::Expr::Discard { value, .. } => collect_known_callable_uses_in_expr(value, uses),
        sem::Expr::Handle {
            body,
            restart,
            span,
        } => {
            let descriptor = restart_descriptor(uses, restart, *span);
            if !uses.restarts.contains(&descriptor) {
                uses.restarts.push(descriptor);
            }
            collect_known_callable_uses_in_expr(body, uses);
            if let Some(guard) = &restart.guard {
                collect_known_callable_uses_in_expr(guard, uses);
            }
            collect_known_callable_uses_in_expr(&restart.body, uses);
        }
        sem::Expr::Block {
            exit,
            body,
            cleanup,
            ..
        } => {
            if let Some(exit) = exit
                && !uses.exits.contains(&exit.result_kinds)
            {
                uses.exits.push(exit.result_kinds.clone());
            }
            collect_known_callable_uses_in_block(body, uses);
            if let Some(cleanup) = cleanup {
                collect_known_callable_uses_in_block(cleanup, uses);
            }
        }
        sem::Expr::ConstI64 { .. }
        | sem::Expr::ConstF64 { .. }
        | sem::Expr::Const32 { .. }
        | sem::Expr::ConstBool { .. }
        | sem::Expr::ConstChar { .. }
        | sem::Expr::StringLiteral { .. }
        | sem::Expr::SymbolLiteral { .. }
        | sem::Expr::Local { .. }
        | sem::Expr::Capture { .. }
        | sem::Expr::ConstantRef { .. }
        | sem::Expr::SlotDefault { .. }
        | sem::Expr::ClassObject { .. }
        | sem::Expr::TypeObject { .. }
        | sem::Expr::GenericFunctionObject { .. }
        | sem::Expr::Error { .. } => {}
    }
}

pub(super) fn push_known_callable_use(uses: &mut CallableUses, callable: sem::KnownCallable) {
    match callable {
        sem::KnownCallable::DirectFunction(function) => {
            push_unique(&mut uses.functions, function);
        }
        sem::KnownCallable::GenericFunction(generic) => {
            push_unique(&mut uses.generics, generic);
        }
    }
}

pub(super) fn push_unique<T: PartialEq>(values: &mut Vec<T>, value: T) {
    if !values.contains(&value) {
        values.push(value);
    }
}

pub(super) fn callable_signature_from_sem(
    signatures: &mut Vec<CallableSignature>,
    params: &[sem::ValueKind],
    param_callable_sigs: &[Option<sem::CallableSignature>],
    rets: &[sem::ValueKind],
    ret_callable_sigs: &[Option<sem::CallableSignature>],
) -> Result<CallableSignature, LowerError> {
    let params = params
        .iter()
        .copied()
        .enumerate()
        .map(|(index, kind)| {
            value_kind_with_sem_callable_signature(
                signatures,
                kind,
                param_callable_sigs
                    .get(index)
                    .and_then(|signature| signature.as_ref()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let rets = rets
        .iter()
        .copied()
        .enumerate()
        .map(|(index, kind)| {
            value_kind_with_sem_callable_signature(
                signatures,
                kind,
                ret_callable_sigs
                    .get(index)
                    .and_then(|signature| signature.as_ref()),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CallableSignature {
        params,
        rets,
        keywords: Vec::new(),
        rest: false,
    })
}

/// `signature`, whose last `names.len()` parameters are `#key` parameters
/// named `names`, with those taken as boxed values and recorded as its
/// keywords, at their declared kinds.
pub(super) fn with_keywords(
    mut signature: CallableSignature,
    names: &[String],
) -> CallableSignature {
    let required = signature.params.len().saturating_sub(names.len());
    let kinds = signature.params.split_off(required);
    signature
        .params
        .extend(kinds.iter().map(|_| ValueKind::Any));
    signature.keywords = names
        .iter()
        .zip(kinds)
        .map(|(name, kind)| CallableKeyword {
            name: name.clone(),
            kind,
        })
        .collect();
    signature
}

/// The names of `keywords`.
pub(super) fn keyword_names(keywords: &[sem::KeywordParam]) -> Vec<String> {
    keywords
        .iter()
        .map(|keyword| keyword.name.clone())
        .collect()
}

pub(super) fn value_kind_with_sem_callable_signature(
    signatures: &mut Vec<CallableSignature>,
    kind: sem::ValueKind,
    callable_signature: Option<&sem::CallableSignature>,
) -> Result<ValueKind, LowerError> {
    if let Some(signature) = callable_signature {
        let sig = intern_sem_callable_signature(signatures, signature)?;
        return Ok(ValueKind::Closure(Some(sig)));
    }
    value_kind(kind)
}

pub(super) fn intern_sem_callable_signature(
    signatures: &mut Vec<CallableSignature>,
    signature: &sem::CallableSignature,
) -> Result<CallableSigId, LowerError> {
    let mut lowered = callable_signature_from_sem(
        signatures,
        &signature.params,
        &signature.param_sigs,
        &signature.results,
        &signature.result_sigs,
    )?;
    lowered
        .params
        .extend(signature.keywords.iter().map(|_| ValueKind::Any));
    lowered.keywords = lowered_keywords(&signature.keywords)?;
    lowered.rest = signature.rest;
    Ok(intern_callable_signature(signatures, lowered))
}

/// `keywords` at their lowered kinds.
pub(super) fn lowered_keywords(
    keywords: &[sem::CallableKeyword],
) -> Result<Vec<CallableKeyword>, LowerError> {
    keywords
        .iter()
        .map(|keyword| {
            Ok(CallableKeyword {
                name: keyword.name.clone(),
                kind: value_kind(keyword.kind)?,
            })
        })
        .collect()
}

/// Returns the id [`intern_sem_callable_signature`] gave `signature`; every
/// signature sem records is interned before bodies are lowered, by
/// [`intern_recorded_signatures`].
pub(super) fn sem_callable_signature_id(
    ids: &LowerIds,
    signature: &sem::CallableSignature,
) -> Result<CallableSigId, LowerError> {
    let kind = |kind: sem::ValueKind, nested: Option<&sem::CallableSignature>| match nested {
        Some(nested) => {
            sem_callable_signature_id(ids, nested).map(|sig| ValueKind::Closure(Some(sig)))
        }
        None => value_kind(kind),
    };
    let lowered = CallableSignature {
        params: signature
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| kind(*param, signature.param_sig(index)))
            .chain(signature.keywords.iter().map(|_| Ok(ValueKind::Any)))
            .collect::<Result<Vec<_>, _>>()?,
        rets: signature
            .results
            .iter()
            .enumerate()
            .map(|(index, result)| kind(*result, signature.result_sig(index)))
            .collect::<Result<Vec<_>, _>>()?,
        keywords: lowered_keywords(&signature.keywords)?,
        rest: signature.rest,
    };
    ids.call_sigs
        .iter()
        .position(|candidate| *candidate == lowered)
        .map(|index| CallableSigId(u32::try_from(index).unwrap_or(u32::MAX)))
        .ok_or_else(|| invalid_semantic("callable signature id is missing"))
}

/// Interns every callable signature sem records on a value lowering may
/// type by it: locals, captures, constants and slots, beside the function
/// and closure signatures interned with their code. Bodies then only look
/// signatures up.
pub(super) fn intern_recorded_signatures(
    signatures: &mut Vec<CallableSignature>,
    module: &sem::Module,
) -> Result<(), LowerError> {
    let locals = module
        .functions
        .iter()
        .flat_map(|function| &function.locals)
        .chain(module.methods.iter().flat_map(|method| &method.locals))
        .chain(module.closures.iter().flat_map(|closure| &closure.locals))
        .map(|local| local.callable_signature.as_ref());
    let captures = module
        .closures
        .iter()
        .flat_map(|closure| &closure.captures)
        .map(|capture| capture.callable_signature.as_ref());
    let constants = module
        .constants
        .iter()
        .map(|constant| constant.callable_signature.as_ref());
    let slots = module
        .classes
        .iter()
        .flat_map(|class| {
            class
                .direct_slots
                .iter()
                .map(|slot| &slot.callable_signature)
        })
        .chain(module.classes.iter().flat_map(|class| {
            class
                .effective_slots
                .iter()
                .map(|slot| &slot.callable_signature)
        }))
        .map(Option::as_ref);
    let generic_results = module
        .generics
        .iter()
        .flat_map(|generic| generic.result_callable_sigs.iter().map(Option::as_ref));
    for signature in locals
        .chain(captures)
        .chain(constants)
        .chain(slots)
        .chain(generic_results)
        .flatten()
    {
        intern_sem_callable_signature(signatures, signature)?;
    }
    Ok(())
}

pub(super) fn generic_callable_signature(
    module: &sem::Module,
    generic: &sem::GenericFunction,
) -> Result<CallableSignature, LowerError> {
    let required = generic.arity.saturating_sub(generic.keywords.len());
    let signature = CallableSignature {
        params: (0..generic.arity)
            .map(|index| {
                if index < required {
                    Ok(dispatcher_param_kind(module, generic, index))
                } else {
                    value_kind(
                        generic
                            .param_kinds
                            .get(index)
                            .copied()
                            .flatten()
                            .unwrap_or(sem::ValueKind::Any),
                    )
                }
            })
            .collect::<Result<Vec<_>, _>>()?,
        rets: generic
            .result_kinds
            .iter()
            .copied()
            .map(value_kind)
            .collect::<Result<Vec<_>, _>>()?,
        keywords: Vec::new(),
        rest: false,
    };
    Ok(with_keywords(signature, &keyword_names(&generic.keywords)))
}

pub(super) fn intern_callable_signature(
    signatures: &mut Vec<CallableSignature>,
    signature: CallableSignature,
) -> CallableSigId {
    if let Some(index) = signatures
        .iter()
        .position(|candidate| *candidate == signature)
    {
        return CallableSigId(u32::try_from(index).unwrap_or(u32::MAX));
    }
    let id = CallableSigId(u32::try_from(signatures.len()).unwrap_or(u32::MAX));
    signatures.push(signature);
    id
}

/// Returns whether callables of signatures `lhs` and `rhs` take and return
/// their values in the same register types, which is all the tape checks of
/// a callable's signature.
pub(super) fn callable_registers_agree(lhs: &CallableSignature, rhs: &CallableSignature) -> bool {
    lhs.params.len() == rhs.params.len()
        && lhs.rets.len() == rhs.rets.len()
        && lhs
            .params
            .iter()
            .zip(&rhs.params)
            .chain(lhs.rets.iter().zip(&rhs.rets))
            .all(|(lhs, rhs)| shares_register_type(*lhs, *rhs))
}

/// Returns whether values of lowered kinds `lhs` and `rhs` are held in the
/// same tape register type: every object and metaobject kind shares one, as
/// do functions and closures of any signature.
pub(super) fn shares_register_type(lhs: ValueKind, rhs: ValueKind) -> bool {
    let object = |kind| {
        matches!(
            kind,
            ValueKind::Object(_)
                | ValueKind::ClassObject(_)
                | ValueKind::GenericFunctionObject(_)
                | ValueKind::MethodObject(_)
                | ValueKind::SlotDescriptorObject
        )
    };
    match (lhs, rhs) {
        (ValueKind::Function(_), ValueKind::Function(_))
        | (ValueKind::Closure(_), ValueKind::Closure(_)) => true,
        _ => lhs == rhs || (object(lhs) && object(rhs)),
    }
}

/// The register kind every value crosses a callable value's boxed entry at:
/// the boxed callable ABI. Every value, a callable too, is a boxed
/// `<object>`, whatever the caller and the callee declare, so the tape's
/// signature check at `call.indirect` always passes and the callee's entry
/// ([`sem::EntryCheck`]) and the caller's result checks decide what each
/// side may rely on. Only untyped calls whose shape differs from the
/// value's typed entry take it ([`BodyLowering::call_untyped`]).
pub(super) const BOXED_WIRE: ValueKind = ValueKind::Any;

/// The shape of a call taking `params` and returning `rets`, which a
/// callable value records for its typed entry ([`Instr::CallableNew`]): a
/// hash of what a caller must agree on to call that entry directly. It
/// covers each value's tape register type and, for a typed callable
/// parameter, its full signature, since the entry relies on the value it
/// is passed having that signature's typed entry. A callable result is any
/// callable value, which an untyped caller takes as one.
///
/// A signature's keywords, names and declared kinds, are part of its
/// shape: its typed entry takes them boxed after the required parameters.
///
/// The hash is of the signature's text, so units compiled apart agree on
/// it. Two different signatures with the same hash would let the caller
/// call the typed entry with registers the tape refuses, a trap, never a
/// misread value.
pub(super) fn callable_shape(
    signatures: &[CallableSignature],
    params: &[ValueKind],
    keywords: &[CallableKeyword],
    rest: bool,
    rets: &[ValueKind],
) -> u64 {
    let mut text = String::new();
    for kind in params {
        shape_text(signatures, *kind, true, &mut text);
    }
    let rest_bit = if rest {
        text.push_str("#rest");
        REST_SHAPE
    } else {
        0
    };
    let keyword_bit = if keywords.is_empty() {
        0
    } else {
        KEYWORD_SHAPE
    };
    if !keywords.is_empty() {
        text.push_str("#key");
        for keyword in keywords {
            text.push_str(&keyword.name);
            text.push(':');
            shape_text(signatures, keyword.kind, true, &mut text);
            text.push(';');
        }
    }
    text.push_str("->");
    for kind in rets {
        shape_text(signatures, *kind, false, &mut text);
    }
    // FNV-1a.
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let results =
        u64::try_from(rets.len()).map_or(RESULTS_SHAPE_MAX, |count| count.min(RESULTS_SHAPE_MAX));
    let required = params
        .len()
        .saturating_sub(keywords.len() + usize::from(rest));
    let required =
        u64::try_from(required).map_or(PARAMS_SHAPE_MAX, |count| count.min(PARAMS_SHAPE_MAX));
    (hash & !(KEYWORD_SHAPE | RESULTS_SHAPE | PARAMS_SHAPE | REST_SHAPE))
        | keyword_bit
        | rest_bit
        | (results << RESULTS_SHAPE_SHIFT)
        | (required << PARAMS_SHAPE_SHIFT)
}

/// The bit of a [`callable_shape`] set exactly when the value takes a
/// `#rest` parameter. Such a value's boxed entry takes every argument in
/// one `<vector>`, after their count as an `<integer>`, and makes the
/// vector of those after its required ones itself; a call through an
/// untyped value tests the bit when the program has such a value, and
/// `apply` always does. The count's register type keeps a caller that
/// does not test the bit from passing the value its arguments one by one:
/// the tape refuses that call rather than misread an argument. Whether
/// the program has such a value, like the counts `apply` tests, is a fact
/// of the whole program that each compile lowers every body against.
pub(super) const REST_SHAPE: u64 = 1 << 46;

/// The bit of a [`callable_shape`] set exactly when the value takes
/// keywords. Such a value holds, in its typed entry's place, a keyword
/// entry: it takes the arguments boxed, as the boxed entry does, then a
/// keyword tail, the names and values of the keywords the call passes, and
/// returns its results boxed. Its boxed entry passes no keywords. A call
/// passing keywords tests the bit, so a call passing none, and every value
/// that takes none, keeps the plain boxed callable ABI.
pub(super) const KEYWORD_SHAPE: u64 = 1 << 63;

/// Where a [`callable_shape`] holds how many results the value's entries
/// return, up to [`RESULTS_SHAPE_MAX`]: in the bits of [`RESULTS_SHAPE`].
///
/// The boxed callable ABI returns as many boxed results as the value
/// declares, and the tape checks that a call expects exactly as many. A
/// call through an untyped value that wants fewer, keeping the first or
/// discarding them all as a `=> ()` body's last call does, tests these
/// bits to call with the count the value returns
/// ([`BodyLowering::call_entry_keeping`]).
pub(super) const RESULTS_SHAPE_SHIFT: u32 = 55;

/// The largest result count a [`callable_shape`] records exactly.
pub(super) const RESULTS_SHAPE_MAX: u64 = 0xFF;

/// The bits of a [`callable_shape`] holding its result count; see
/// [`RESULTS_SHAPE_SHIFT`].
pub(super) const RESULTS_SHAPE: u64 = RESULTS_SHAPE_MAX << RESULTS_SHAPE_SHIFT;

/// Where a [`callable_shape`] holds how many required arguments the
/// value's entries take, up to [`PARAMS_SHAPE_MAX`]: in the bits of
/// [`PARAMS_SHAPE`].
///
/// The boxed callable ABI passes as many boxed arguments as the call has,
/// and the tape traps a call whose count is not the callee's. A call
/// through a boxed or keyword entry tests these bits first and signals
/// `<argument-count-error>` when they differ
/// ([`BodyLowering::call_entry_counted`]).
pub(super) const PARAMS_SHAPE_SHIFT: u32 = 47;

/// The largest required-argument count a [`callable_shape`] records
/// exactly. A call passing this many or more is not tested, and the tape
/// still checks it.
pub(super) const PARAMS_SHAPE_MAX: u64 = 0xFF;

/// The bits of a [`callable_shape`] holding its required-argument count;
/// see [`PARAMS_SHAPE_SHIFT`].
pub(super) const PARAMS_SHAPE: u64 = PARAMS_SHAPE_MAX << PARAMS_SHAPE_SHIFT;

/// The bits of a [`callable_shape`] that count what its boxed and keyword
/// entries take and return, and whether they take `#rest`, which a value
/// sharing another's boxed entry
/// ([`BoxedEntry::Shared`]) takes from that value's shape.
pub(crate) const ENTRY_COUNTS_SHAPE: u64 = PARAMS_SHAPE | RESULTS_SHAPE | REST_SHAPE;

/// Writes `kind`'s part of a [`callable_shape`]: its register type, and a
/// typed callable's signature when `full`.
pub(super) fn shape_text(
    signatures: &[CallableSignature],
    kind: ValueKind,
    full: bool,
    text: &mut String,
) {
    let code = match kind {
        ValueKind::Any => "a",
        ValueKind::I64 => "i",
        ValueKind::F64 => "f",
        ValueKind::I32 => "w",
        ValueKind::U32 => "u",
        ValueKind::F32 => "s",
        ValueKind::U64 => "q",
        ValueKind::Bool => "b",
        ValueKind::Char => "c",
        ValueKind::Position => "p",
        ValueKind::Object(_)
        | ValueKind::ClassObject(_)
        | ValueKind::GenericFunctionObject(_)
        | ValueKind::MethodObject(_)
        | ValueKind::SlotDescriptorObject => "o",
        ValueKind::Closure(Some(sig)) if full => {
            text.push_str("c(");
            if let Some(signature) = signatures.get(sig.0 as usize) {
                for kind in &signature.params {
                    shape_text(signatures, *kind, true, text);
                }
                text.push_str("->");
                for kind in &signature.rets {
                    shape_text(signatures, *kind, true, text);
                }
            }
            ")"
        }
        ValueKind::Closure(_) => "c",
        ValueKind::Entry => "e",
        ValueKind::Function(_) => "F",
        ValueKind::Aggregate => "g",
        ValueKind::Exn => "x",
        ValueKind::Str => "t",
        ValueKind::Array(ArrayKind::Str) => "[t]",
        ValueKind::Array(ArrayKind::Any) => "[a]",
    };
    text.push_str(code);
    text.push(',');
}

/// Writes signature `sig` as source writes it, such as
/// `callable(<integer>) => <circle>`, which names its adapter
/// ([`Lowering::lower_adapter`]) and the sites of its checks.
pub(super) fn signature_label(
    module: &sem::Module,
    signatures: &[CallableSignature],
    sig: CallableSigId,
) -> String {
    let kind = |kind: &ValueKind| match *kind {
        ValueKind::I64 => String::from("<integer>"),
        ValueKind::Closure(Some(inner)) => signature_label(module, signatures, inner),
        ValueKind::Closure(None) => String::from("<callable>"),
        ValueKind::Bool | ValueKind::Char | ValueKind::Position => {
            format!("{}", kind_expected(module, *kind).display(module))
        }
        ValueKind::Object(Some(class)) => format!("{}", class_expected(class).display(module)),
        ValueKind::ClassObject(Some(class)) => {
            format!("{}", class_object_expected(class).display(module))
        }
        kind if is_unboxed_number(kind) => {
            format!("{}", kind_expected(module, kind).display(module))
        }
        _ => String::from("<object>"),
    };
    let Some(signature) = signatures.get(sig.0 as usize) else {
        return String::from("<callable>");
    };
    let params = signature.params.iter().map(kind).collect::<Vec<_>>();
    let rets = signature.rets.iter().map(kind).collect::<Vec<_>>();
    match rets.as_slice() {
        [ret] => format!("callable({}) => {ret}", params.join(", ")),
        _ => format!("callable({}) => ({})", params.join(", "), rets.join(", ")),
    }
}

/// The signature of `kind`, when it is a typed callable.
pub(super) fn typed_callable(kind: &ValueKind) -> Option<CallableSigId> {
    match kind {
        ValueKind::Closure(Some(sig)) => Some(*sig),
        _ => None,
    }
}

/// Returns what a typed entry (a callable thunk, a closure body, an exit
/// procedure, a restart guard) must check a `kind` parameter is, if
/// anything; see [`sem::EntryTarget::for_guard_kind`]. A dispatcher checks
/// a `use-value` replacement for a failed send's result the same way.
///
/// A `call.indirect` caller holding an untyped `<callable>` supplies whatever
/// classes it has, and the tape's `object` register type erases them, so an
/// entry that may be called that way (a callable thunk, a closure, an exit
/// procedure) checks each object parameter narrower than `<object>`, and
/// each class object parameter, before its body relies on the class.
/// Unboxed numbers, booleans and callables are distinct register types the
/// tape checks itself.
pub(super) fn entry_target(kind: ValueKind) -> Option<sem::EntryTarget> {
    match kind {
        ValueKind::Object(Some(class)) if class != sem::OBJECT_CLASS_ID => {
            Some(sem::EntryTarget::Instance(class))
        }
        ValueKind::ClassObject(Some(class)) => Some(sem::EntryTarget::ClassObject(class)),
        _ => None,
    }
}

/// Emits the check that `value`, of `kind`, is what `target` requires into
/// `code` and returns the register of the checked value. A class check
/// failing signals a [`TypeErrorKind::Entry`] error at `site`, and a range
/// check a [`TypeErrorKind::Range`] one, whose replacement is checked again.
/// A value already in a number or boolean register needs no
/// [`sem::EntryTarget::Unbox`] check; a boxed one is checked by
/// [`BodyLowering::unwire`].
pub(super) fn entry_check(
    code: &mut CodeBuffer<'_>,
    target: sem::EntryTarget,
    value: Reg,
    kind: ValueKind,
    site: String,
    span: Span,
) -> Reg {
    match target {
        // A union parameter's body checks it on entry.
        sem::EntryTarget::Unbox(_) | sem::EntryTarget::Union(_) => value,
        sem::EntryTarget::Range(range) => {
            let type_error =
                type_error_site(TypeErrorKind::Range, range_expected(range), site, span);
            code.range_check(value, range, type_error, span)
        }
        sem::EntryTarget::Instance(class) => {
            let dst = code.alloc(kind);
            code.instructions.push(Instr::CastObject {
                dst,
                value,
                input: kind,
                class,
                type_error: type_error_site(
                    TypeErrorKind::Entry,
                    class_expected(class),
                    site,
                    span,
                ),
                span,
            });
            dst
        }
        sem::EntryTarget::ClassObject(bound) => {
            let dst = code.alloc(kind);
            code.instructions.push(Instr::CastClassObject {
                dst,
                value,
                input: kind,
                bound,
                type_error: type_error_site(
                    TypeErrorKind::Entry,
                    class_object_expected(bound),
                    site,
                    span,
                ),
                span,
            });
            dst
        }
    }
}

/// Whether an argument of `actual` kind goes to a typed entry's parameter
/// of `param` kind as it is: the same kind, any callable for an untyped
/// one, or a runtime object for one, whose class the entry checks.
pub(super) fn typed_arg_fits(param: ValueKind, actual: ValueKind) -> bool {
    param == actual
        || matches!(
            (param, actual),
            (ValueKind::Closure(None), ValueKind::Closure(_))
                | (ValueKind::Object(_), ValueKind::Object(_))
                | (ValueKind::ClassObject(_), ValueKind::ClassObject(_))
        )
}

/// Whether the tape code for `instr` runs straight through, so what the
/// tape proved about registers before it still holds after it: no label,
/// branch, or check that branches to signal a failure.
pub(super) fn keeps_projections(instr: &Instr) -> bool {
    matches!(
        instr,
        Instr::ConstI64 { .. }
            | Instr::ConstF64 { .. }
            | Instr::Const32 { .. }
            | Instr::ConstBool { .. }
            | Instr::ConstU64 { .. }
            | Instr::ConstStr { .. }
            | Instr::ConstClass { .. }
            | Instr::ConstFunction { .. }
            | Instr::StringLiteral { .. }
            | Instr::SymbolLiteral { .. }
            | Instr::VectorLiteral { .. }
            | Instr::ClosureNew { .. }
            | Instr::CallableNew { .. }
            | Instr::OpenCallable { .. }
            | Instr::CaptureGet { .. }
            | Instr::BoxValue { .. }
            | Instr::Move { .. }
            | Instr::ArrayNew { .. }
            | Instr::ArrayLen { .. }
            | Instr::ArrayGet { .. }
            | Instr::StrEq { .. }
            | Instr::AddU64 { .. }
            | Instr::AndU64 { .. }
            | Instr::U64Field { .. }
            | Instr::EqU64 { .. }
            | Instr::Call { .. }
            | Instr::CallIndirect { .. }
            | Instr::RuntimeCall { .. }
            | Instr::HostCall { .. }
            | Instr::MakeObject { .. }
    )
}

/// Names an entry check typing does not classify: source parameter `index`
/// (counting from zero, without a closure's environment) of the lowered
/// function `function`, as `entry:<function>:<index>`.
pub(super) fn entry_site_name(function: &str, index: usize) -> String {
    format!("entry:{function}:{index}")
}

impl<'module> BodyLowering<'module> {
    /// The kind of a `<vector>` object register.
    pub(super) fn vector_kind(&self) -> Result<ValueKind, LowerError> {
        builtin_class(self.module, sem::BuiltinValueClass::Vector)
            .map(|class| ValueKind::Object(Some(class)))
            .ok_or_else(|| invalid_semantic("the <vector> class is missing"))
    }

    /// Pushes the parameters of the boxed entry of a value taking `#rest`
    /// after `required` arguments ([`REST_SHAPE`]): how many arguments the
    /// call passes, and a `<vector>` of them. Returns the required ones as
    /// boxed wires, read from the vector, and a new constant `<vector>` of
    /// the others, the rest parameter's. A call passing fewer than
    /// `required` signals `<argument-count-error>`, and the entry returns
    /// its `returned` results unless a handler supplies them.
    pub(super) fn push_rest_params(
        &mut self,
        required: usize,
        returned: usize,
        span: Span,
    ) -> Result<(Vec<Value>, Value), LowerError> {
        let count = self.push_param("$count", ValueKind::I64);
        let arguments = self.push_param("$arguments", self.vector_kind()?);
        let at_least = self.const_i64(required, span);
        let enough = self.alloc(ValueKind::Bool);
        // The count and vector registers are the entry's parameters.
        let (short, ok) = (self.alloc_label(), self.alloc_label());
        self.instructions.extend([
            Instr::I64Compare {
                dst: enough.reg,
                op: sem::CompareOp::Ge,
                lhs: count.reg,
                rhs: at_least.reg,
                span,
            },
            Instr::Branch {
                cond: enough.reg,
                then_label: ok,
                else_label: short,
                span,
            },
            Instr::Label { label: short },
        ]);
        let results = (0..returned)
            .map(|_| self.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        self.signal_argument_count_of(at_least, count, &results, span)?;
        self.instructions.extend([
            Instr::Return {
                values: results.iter().map(|result| result.reg).collect(),
                span,
            },
            Instr::Label { label: ok },
        ]);
        let wires = (0..required)
            .map(|index| self.vector_element(arguments, index, span))
            .collect::<Vec<_>>();
        let rest = self.alloc(self.vector_kind()?);
        self.instructions.push(Instr::RuntimeCall {
            dst: rest.reg,
            op: RuntimeOp::VectorTail,
            args: vec![arguments.reg, at_least.reg],
            kind: rest.kind,
            span,
        });
        Ok((wires, rest))
    }

    /// An `<integer>` constant of `value`, a count or index.
    pub(super) fn const_i64(&mut self, value: usize, span: Span) -> Value {
        let reg = self.alloc(ValueKind::I64);
        self.instructions.push(Instr::ConstI64 {
            dst: reg.reg,
            value: i64::try_from(value).unwrap_or(i64::MAX),
            span,
        });
        reg
    }

    /// The element at `index` of `vector`, boxed, which lowering knows is
    /// inside it.
    pub(super) fn vector_element(&mut self, vector: Value, index: usize, span: Span) -> Value {
        let at = self.const_i64(index, span);
        let element = self.alloc(BOXED_WIRE);
        self.instructions.push(Instr::RuntimeCall {
            dst: element.reg,
            op: RuntimeOp::VectorElement,
            args: vec![vector.reg, at.reg],
            kind: BOXED_WIRE,
            span,
        });
        element
    }

    /// Pushes a boxed entry's keyword tail ([`BOXED_WIRE`]): the names of
    /// the keywords the call passes, as tape strings, and their values,
    /// boxed, in the same order.
    pub(super) fn push_keyword_tail(&mut self) -> (Value, Value) {
        (
            self.push_param("$keywords", ValueKind::Array(ArrayKind::Str)),
            self.push_param("$keyword-values", ValueKind::Array(ArrayKind::Any)),
        )
    }

    /// Makes the keyword tail of a boxed call passing `names` with `values`,
    /// already boxed.
    pub(super) fn keyword_tail(
        &mut self,
        names: &[String],
        values: &[Value],
        span: Span,
    ) -> (Value, Value) {
        let name_regs = names
            .iter()
            .map(|name| {
                let reg = self.alloc(ValueKind::Str);
                self.instructions.push(Instr::ConstStr {
                    dst: reg.reg,
                    value: name.clone(),
                    span,
                });
                reg.reg
            })
            .collect();
        let tail_names = self.alloc(ValueKind::Array(ArrayKind::Str));
        self.instructions.push(Instr::ArrayNew {
            dst: tail_names.reg,
            kind: ArrayKind::Str,
            values: name_regs,
            span,
        });
        let tail_values = self.alloc(ValueKind::Array(ArrayKind::Any));
        self.instructions.push(Instr::ArrayNew {
            dst: tail_values.reg,
            kind: ArrayKind::Any,
            values: values.iter().map(|value| value.reg).collect(),
            span,
        });
        (tail_names, tail_values)
    }

    /// Signals `<unknown-keyword-error>` for the keyword the tape string
    /// `name` names; a handler recovers at its own `handle`, so the call
    /// does not go on.
    pub(super) fn signal_unknown_keyword(
        &mut self,
        name: Reg,
        span: Span,
    ) -> Result<(), LowerError> {
        self.signal_unknown_keyword_into(name, Vec::new(), span)
    }

    /// [`Self::signal_unknown_keyword`], whose resumption values, which no
    /// handler supplies, would land in `dsts`: what a call that cannot be
    /// made produces instead of its results.
    pub(super) fn signal_unknown_keyword_into(
        &mut self,
        name: Reg,
        dsts: Vec<Reg>,
        span: Span,
    ) -> Result<(), LowerError> {
        let class = self
            .module
            .condition_class(sem::ConditionClass::UnknownKeywordError)
            .ok_or_else(|| invalid_semantic("the <unknown-keyword-error> class is missing"))?;
        let slot = self
            .module
            .classes
            .get(class.0 as usize)
            .and_then(|class| class.effective_slots.first())
            .ok_or_else(|| invalid_semantic("<unknown-keyword-error> has no keyword slot"))?;
        let slot_kind = value_kind(slot.kind)?;
        let symbol = self.alloc(slot_kind);
        self.instructions.push(Instr::RuntimeCall {
            dst: symbol.reg,
            op: RuntimeOp::InternSymbol,
            args: vec![name],
            kind: slot_kind,
            span,
        });
        let condition = self.alloc(ValueKind::Object(Some(class)));
        self.instructions.push(Instr::MakeObject {
            dst: condition.reg,
            class,
            fields: vec![symbol.reg],
            span,
        });
        self.instructions.push(Instr::Signal {
            dsts,
            condition: condition.reg,
            span,
        });
        Ok(())
    }

    /// Calls a callable value with `wired`, its boxed arguments, passing
    /// `keywords` with `keyword_values`, boxed, and writes its boxed
    /// results into `results`: through `keyword_entry`, the entry in its
    /// typed entry's place, with a keyword tail when it takes keywords
    /// ([`KEYWORD_SHAPE`]), and otherwise through `boxed_entry`.
    ///
    /// `takes` is what lowering knows of the value, or that its shape is
    /// to be tested. A value that takes no keywords is called through its
    /// boxed entry, after signalling `<unknown-keyword-error>` for the
    /// first keyword the call passes (one not marked keyword-absent, as
    /// only a typed call passes those), if any. Either entry's results are
    /// kept as [`Self::call_entry_keeping`] keeps them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn call_boxed(
        &mut self,
        [boxed_entry, keyword_entry]: [Value; 2],
        (shape, rest): (Value, Option<KnownCall>),
        takes: TakesKeywords,
        wired: &[Value],
        keywords: &[String],
        keyword_values: &[Value],
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        match takes {
            TakesKeywords::Known(true) => {
                return self.call_with_tail(
                    (keyword_entry, shape),
                    wired,
                    keywords,
                    keyword_values,
                    results,
                    span,
                );
            }
            TakesKeywords::Known(false) => {
                return self.call_without_tail(
                    (boxed_entry, shape, rest),
                    wired,
                    keywords,
                    keyword_values,
                    results,
                    span,
                );
            }
            TakesKeywords::Shape => {}
        }
        let (bit, flag, zero, none) = (
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::Bool),
        );
        let (with, without, join) = (self.alloc_label(), self.alloc_label(), self.alloc_label());
        self.instructions.extend([
            Instr::ConstU64 {
                dst: bit.reg,
                value: KEYWORD_SHAPE,
                span,
            },
            Instr::AndU64 {
                dst: flag.reg,
                lhs: shape.reg,
                rhs: bit.reg,
                span,
            },
            Instr::ConstU64 {
                dst: zero.reg,
                value: 0,
                span,
            },
            Instr::EqU64 {
                dst: none.reg,
                lhs: flag.reg,
                rhs: zero.reg,
                span,
            },
            Instr::Branch {
                cond: none.reg,
                then_label: without,
                else_label: with,
                span,
            },
            Instr::Label { label: with },
        ]);
        self.call_with_tail(
            (keyword_entry, shape),
            wired,
            keywords,
            keyword_values,
            results,
            span,
        )?;
        self.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: without },
        ]);
        self.call_without_tail(
            (boxed_entry, shape, rest),
            wired,
            keywords,
            keyword_values,
            results,
            span,
        )?;
        self.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: join },
        ]);
        Ok(())
    }

    /// Calls the keyword entry of a value of shape `shape`, which takes a
    /// keyword tail.
    pub(super) fn call_with_tail(
        &mut self,
        (entry, shape): (Value, Value),
        wired: &[Value],
        keywords: &[String],
        keyword_values: &[Value],
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        let (names, values) = self.keyword_tail(keywords, keyword_values, span);
        let mut args = wired.to_vec();
        args.extend([names, values]);
        self.call_entry_counted((entry, shape), &args, wired.len(), results, span)
    }

    /// Calls the boxed entry of a value of shape `shape`, which takes no
    /// keyword tail, after signalling for the first keyword the call
    /// passes, if any.
    pub(super) fn call_without_tail(
        &mut self,
        (entry, shape, rest): (Value, Value, Option<KnownCall>),
        wired: &[Value],
        keywords: &[String],
        keyword_values: &[Value],
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        let done = self.alloc_label();
        for (name, value) in keywords.iter().zip(keyword_values) {
            let absent = self.alloc(ValueKind::Bool);
            let (passed, next) = (self.alloc_label(), self.alloc_label());
            self.instructions.extend([
                Instr::RuntimeCall {
                    dst: absent.reg,
                    op: RuntimeOp::IsKeywordAbsent,
                    args: vec![value.reg],
                    kind: ValueKind::Bool,
                    span,
                },
                Instr::Branch {
                    cond: absent.reg,
                    then_label: next,
                    else_label: passed,
                    span,
                },
                Instr::Label { label: passed },
            ]);
            let text = self.alloc(ValueKind::Str);
            self.instructions.push(Instr::ConstStr {
                dst: text.reg,
                value: name.clone(),
                span,
            });
            let dsts = results.iter().map(|result| result.reg).collect();
            self.signal_unknown_keyword_into(text.reg, dsts, span)?;
            self.instructions.extend([
                Instr::Jump { label: done, span },
                Instr::Label { label: next },
            ]);
        }
        self.call_boxed_entry((entry, shape, rest), wired, results, span)?;
        self.instructions.extend([
            Instr::Jump { label: done, span },
            Instr::Label { label: done },
        ]);
        Ok(())
    }

    /// Calls the boxed entry `entry` of a callable value of shape `shape`
    /// with `wired`, its boxed arguments, into `results`, keeping them as
    /// [`Self::call_entry_keeping`] does, once the shape says the value
    /// takes as many arguments ([`Self::call_entry_counted`]). A value
    /// taking `#rest` ([`REST_SHAPE`]) gets the arguments' count and a
    /// `<vector>` of them instead, and counts them itself. `known` is what
    /// lowering knows of the value's signature, which the tape knows too
    /// and checks the call against; otherwise, when the program has a value
    /// taking `#rest`, the shape is tested for it.
    pub(super) fn call_boxed_entry(
        &mut self,
        (entry, shape, known): (Value, Value, Option<KnownCall>),
        wired: &[Value],
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        match known {
            Some(known) if known.rest => {
                let arguments = self.argument_vector(wired, span)?;
                self.call_entry_returning(entry, &arguments, results, known.returned, span);
                return Ok(());
            }
            Some(known) if known.required == wired.len() => {
                self.call_entry_returning(entry, wired, results, known.returned, span);
                return Ok(());
            }
            Some(_) => return self.signal_argument_count(shape, wired.len(), results, span),
            None if !self.ids.rest_values => {
                return self.call_entry_counted((entry, shape), wired, wired.len(), results, span);
            }
            None => {}
        }
        let (rest, each, join) = (self.alloc_label(), self.alloc_label(), self.alloc_label());
        self.branch_on_rest_shape(shape, rest, each, span);
        self.instructions.push(Instr::Label { label: rest });
        let arguments = self.argument_vector(wired, span)?;
        self.call_entry_keeping(entry, &arguments, results, Some(shape), span);
        self.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: each },
        ]);
        // A count no value of this program takes one by one is one the
        // tape would refuse where it knows the values a register may hold.
        if self.boxed_argument_counts().contains(&wired.len()) {
            self.call_entry_counted((entry, shape), wired, wired.len(), results, span)?;
        } else {
            self.signal_argument_count(shape, wired.len(), results, span)?;
        }
        self.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: join },
        ]);
        Ok(())
    }

    /// Signals the `<argument-count-error>` of a call passing `passed`
    /// arguments, a count or an `<integer>` register, to the value of shape
    /// `shape`, which takes another number; the resumption values, which
    /// no handler supplies, would land in `results`.
    pub(super) fn signal_argument_count(
        &mut self,
        shape: Value,
        passed: impl Into<ArgumentCount>,
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        let takes = self.alloc(ValueKind::I64);
        self.instructions.push(Instr::U64Field {
            dst: takes.reg,
            src: shape.reg,
            shift: PARAMS_SHAPE_SHIFT,
            mask: PARAMS_SHAPE_MAX,
            span,
        });
        self.signal_argument_count_of(takes, passed, results, span)
    }

    /// [`Self::signal_argument_count`] for a value taking `takes`
    /// arguments, an `<integer>` register.
    pub(super) fn signal_argument_count_of(
        &mut self,
        takes: Value,
        passed: impl Into<ArgumentCount>,
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        let class = self
            .module
            .condition_class(sem::ConditionClass::ArgumentCountError)
            .ok_or_else(|| invalid_semantic("the <argument-count-error> class is missing"))?;
        let passed = match passed.into() {
            ArgumentCount::Known(count) => self.const_i64(count, span),
            ArgumentCount::Register(count) => count,
        };
        let condition = self.alloc(ValueKind::Object(Some(class)));
        self.instructions.extend([
            Instr::MakeObject {
                dst: condition.reg,
                class,
                fields: vec![takes.reg, passed.reg],
                span,
            },
            Instr::Signal {
                dsts: results.iter().map(|result| result.reg).collect(),
                condition: condition.reg,
                span,
            },
        ]);
        // A signal ends its block; what a handler supplies lands after it.
        let resumed = self.alloc_label();
        self.instructions.extend([
            Instr::Jump {
                label: resumed,
                span,
            },
            Instr::Label { label: resumed },
        ]);
        Ok(())
    }

    /// What a call relies on of the callable value `callee`, when lowering
    /// knows its boxed entry is its signature's: a value made here, which
    /// the tape knows too and checks calls of against that entry. A value
    /// from elsewhere may be an adapter sharing another's boxed entry
    /// ([`BoxedEntry::Shared`]), whose shape alone says what it takes.
    pub(super) fn known_rest(&self, callee: Value) -> Option<KnownCall> {
        if !self.made_here(callee.reg) {
            return None;
        }
        match callee.kind {
            ValueKind::Closure(Some(sig)) => {
                self.ids
                    .call_sigs
                    .get(sig.0 as usize)
                    .map(|signature| KnownCall {
                        rest: signature.rest,
                        required: signature.params.len()
                            - signature.keywords.len()
                            - usize::from(signature.rest),
                        returned: signature.rets.len(),
                    })
            }
            _ => None,
        }
    }

    /// Whether the callable value in `reg` was made in this body with a
    /// boxed entry of its own signature, through any moves.
    pub(super) fn made_here(&self, reg: Reg) -> bool {
        let mut reg = reg;
        for instr in self.instructions.iter().rev() {
            match instr {
                Instr::Move { dst, src, .. } if *dst == reg => reg = *src,
                Instr::CallableNew { dst, boxed, .. } if *dst == reg => {
                    return matches!(boxed, BoxedEntry::Function(_));
                }
                Instr::Call { dsts, .. } | Instr::CallIndirect { dsts, .. }
                    if dsts.contains(&reg) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        false
    }

    /// The arguments a boxed entry taking `#rest` takes for `wired`, boxed
    /// arguments: their count and a `<vector>` of them ([`REST_SHAPE`]).
    pub(super) fn argument_vector(
        &mut self,
        wired: &[Value],
        span: Span,
    ) -> Result<[Value; 2], LowerError> {
        let count = self.const_i64(wired.len(), span);
        let arguments = self.alloc(self.vector_kind()?);
        let class = builtin_class(self.module, sem::BuiltinValueClass::Vector)
            .ok_or_else(|| invalid_semantic("the <vector> class is missing"))?;
        self.instructions.push(Instr::VectorLiteral {
            dst: arguments.reg,
            elements: wired.iter().map(|wire| wire.reg).collect(),
            class,
            span,
        });
        Ok([count, arguments])
    }

    /// Branches to `rest` when the callable value of shape `shape` takes
    /// `#rest` ([`REST_SHAPE`]), and to `each` otherwise.
    pub(super) fn branch_on_rest_shape(
        &mut self,
        shape: Value,
        rest: LabelId,
        each: LabelId,
        span: Span,
    ) {
        let (bit, flag, zero, none) = (
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::Bool),
        );
        self.instructions.extend([
            Instr::ConstU64 {
                dst: bit.reg,
                value: REST_SHAPE,
                span,
            },
            Instr::AndU64 {
                dst: flag.reg,
                lhs: shape.reg,
                rhs: bit.reg,
                span,
            },
            Instr::ConstU64 {
                dst: zero.reg,
                value: 0,
                span,
            },
            Instr::EqU64 {
                dst: none.reg,
                lhs: flag.reg,
                rhs: zero.reg,
                span,
            },
            Instr::Branch {
                cond: none.reg,
                then_label: each,
                else_label: rest,
                span,
            },
        ]);
    }

    /// Calls the boxed entry `entry` of a value lowering knows returns
    /// `returned` results, with `args`, keeping the first `results.len()`
    /// of them in `results`.
    pub(super) fn call_entry_returning(
        &mut self,
        entry: Value,
        args: &[Value],
        results: &[Value],
        returned: usize,
        span: Span,
    ) {
        if returned == results.len() {
            self.call_entry(entry, args, results, span);
            return;
        }
        let all = (0..returned)
            .map(|_| self.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        self.call_entry(entry, args, &all, span);
        for (result, value) in results.iter().zip(&all) {
            self.instructions.push(Instr::Move {
                dst: result.reg,
                src: value.reg,
                span,
            });
        }
    }

    /// Calls the boxed entry `entry` with `args`, into `results`.
    pub(super) fn call_entry(
        &mut self,
        entry: Value,
        args: &[Value],
        results: &[Value],
        span: Span,
    ) {
        self.instructions.push(Instr::CallIndirect {
            dsts: results.iter().map(|result| result.reg).collect(),
            callee: entry.reg,
            args: args.iter().map(|arg| arg.reg).collect(),
            arg_kinds: args.iter().map(|arg| arg.kind).collect(),
            rets: results.iter().map(|result| result.kind).collect(),
            span,
        });
    }

    /// The result counts above `wanted` that a callable value of this
    /// program returns, in increasing order: those a call keeping `wanted`
    /// results tests for ([`Self::call_entry_keeping`]).
    pub(super) fn larger_result_counts(&self, wanted: usize) -> Vec<usize> {
        let mut larger = self
            .ids
            .call_sigs
            .iter()
            .map(|signature| signature.rets.len())
            .filter(|count| *count > wanted)
            .collect::<Vec<_>>();
        larger.sort_unstable();
        larger.dedup();
        larger
    }

    /// Calls the boxed or keyword entry `entry` of a callable value whose
    /// shape is `shape`, into `results`, keeping the first `results.len()`
    /// of however many results it returns, as Dylan does.
    ///
    /// The tape requires a call to expect exactly the results its callee
    /// returns, and the boxed ABI returns as many as the value declares, so
    /// a call wanting fewer tests the count the shape records
    /// ([`RESULTS_SHAPE`]) against each larger count a callable value of
    /// this program returns, and calls with that one. A value returning a
    /// count no value of this program does, one from code installed later,
    /// is called expecting `results.len()`, which the tape checks.
    ///
    /// `shape` is needed only when [`Self::larger_result_counts`] has any
    /// for `results.len()`; without it the call expects `results.len()`.
    pub(super) fn call_entry_keeping(
        &mut self,
        entry: Value,
        args: &[Value],
        results: &[Value],
        shape: Option<Value>,
        span: Span,
    ) {
        let larger = self.larger_result_counts(results.len());
        let Some(shape) = shape.filter(|_| !larger.is_empty()) else {
            self.call_entry(entry, args, results, span);
            return;
        };
        let (mask, count) = (self.alloc(ValueKind::U64), self.alloc(ValueKind::U64));
        let join = self.alloc_label();
        self.instructions.extend([
            Instr::ConstU64 {
                dst: mask.reg,
                value: RESULTS_SHAPE,
                span,
            },
            Instr::AndU64 {
                dst: count.reg,
                lhs: shape.reg,
                rhs: mask.reg,
                span,
            },
        ]);
        for returned in larger {
            let Ok(encoded) = u64::try_from(returned) else {
                continue;
            };
            if encoded > RESULTS_SHAPE_MAX {
                continue;
            }
            let (expected, same) = (self.alloc(ValueKind::U64), self.alloc(ValueKind::Bool));
            let (call, next) = (self.alloc_label(), self.alloc_label());
            self.instructions.extend([
                Instr::ConstU64 {
                    dst: expected.reg,
                    value: encoded << RESULTS_SHAPE_SHIFT,
                    span,
                },
                Instr::EqU64 {
                    dst: same.reg,
                    lhs: count.reg,
                    rhs: expected.reg,
                    span,
                },
                Instr::Branch {
                    cond: same.reg,
                    then_label: call,
                    else_label: next,
                    span,
                },
                Instr::Label { label: call },
            ]);
            let all = (0..returned)
                .map(|_| self.alloc(BOXED_WIRE))
                .collect::<Vec<_>>();
            self.call_entry(entry, args, &all, span);
            for (result, value) in results.iter().zip(&all) {
                self.instructions.push(Instr::Move {
                    dst: result.reg,
                    src: value.reg,
                    span,
                });
            }
            self.instructions.extend([
                Instr::Jump { label: join, span },
                Instr::Label { label: next },
            ]);
        }
        self.call_entry(entry, args, results, span);
        self.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: join },
        ]);
    }

    /// [`Self::call_entry_keeping`] after testing that the value whose
    /// shape is `shape` takes `required` required arguments, as many as
    /// the call passes before any keyword tail. When it takes another
    /// number the call is not made: it signals `<argument-count-error>`
    /// instead, whose resumption values, which no handler supplies, would
    /// land in `results`.
    pub(super) fn call_entry_counted(
        &mut self,
        (entry, shape): (Value, Value),
        args: &[Value],
        required: usize,
        results: &[Value],
        span: Span,
    ) -> Result<(), LowerError> {
        let encoded = u64::try_from(required)
            .ok()
            .filter(|count| *count < PARAMS_SHAPE_MAX);
        let Some(encoded) = encoded else {
            // A count the shape cannot record exactly is left to the tape.
            self.call_entry_keeping(entry, args, results, Some(shape), span);
            return Ok(());
        };
        let (mask, taken, expected, same) = (
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::U64),
            self.alloc(ValueKind::Bool),
        );
        let (call, wrong, done) = (self.alloc_label(), self.alloc_label(), self.alloc_label());
        self.instructions.extend([
            Instr::ConstU64 {
                dst: mask.reg,
                value: PARAMS_SHAPE,
                span,
            },
            Instr::AndU64 {
                dst: taken.reg,
                lhs: shape.reg,
                rhs: mask.reg,
                span,
            },
            Instr::ConstU64 {
                dst: expected.reg,
                value: encoded << PARAMS_SHAPE_SHIFT,
                span,
            },
            Instr::EqU64 {
                dst: same.reg,
                lhs: taken.reg,
                rhs: expected.reg,
                span,
            },
            Instr::Branch {
                cond: same.reg,
                then_label: call,
                else_label: wrong,
                span,
            },
            Instr::Label { label: call },
        ]);
        self.call_entry_keeping(entry, args, results, Some(shape), span);
        self.instructions.extend([
            Instr::Jump { label: done, span },
            Instr::Label { label: wrong },
        ]);
        let class = self
            .module
            .condition_class(sem::ConditionClass::ArgumentCountError)
            .ok_or_else(|| invalid_semantic("the <argument-count-error> class is missing"))?;
        let (takes, passed) = (self.alloc(ValueKind::I64), self.alloc(ValueKind::I64));
        let passed_count = i64::try_from(required)
            .map_err(|_| invalid_semantic("an argument count does not fit an integer"))?;
        let condition = self.alloc(ValueKind::Object(Some(class)));
        self.instructions.extend([
            Instr::U64Field {
                dst: takes.reg,
                src: shape.reg,
                shift: PARAMS_SHAPE_SHIFT,
                mask: PARAMS_SHAPE_MAX,
                span,
            },
            Instr::ConstI64 {
                dst: passed.reg,
                value: passed_count,
                span,
            },
            Instr::MakeObject {
                dst: condition.reg,
                class,
                fields: vec![takes.reg, passed.reg],
                span,
            },
            Instr::Signal {
                dsts: results.iter().map(|result| result.reg).collect(),
                condition: condition.reg,
                span,
            },
            Instr::Jump { label: done, span },
            Instr::Label { label: done },
        ]);
        Ok(())
    }

    /// Reads a boxed call's keyword tail into one boxed value per keyword
    /// in `declared`, the keyword-absent marker ([`RuntimeOp::KeywordAbsent`])
    /// for each the call does not pass, and
    /// signals `<unknown-keyword-error>` for each it passes that is not
    /// declared. A keyword passed twice takes its last value; calls that
    /// name their keywords never pass one twice.
    pub(super) fn parse_keywords(
        &mut self,
        names: Value,
        values: Value,
        declared: &[String],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let slots = if declared.is_empty() {
            Vec::new()
        } else {
            let absent = self.alloc(ValueKind::Any);
            self.instructions.push(Instr::RuntimeCall {
                dst: absent.reg,
                op: RuntimeOp::KeywordAbsent,
                args: Vec::new(),
                kind: ValueKind::Any,
                span,
            });
            declared
                .iter()
                .map(|_| {
                    let slot = self.alloc(ValueKind::Any);
                    self.instructions.push(Instr::Move {
                        dst: slot.reg,
                        src: absent.reg,
                        span,
                    });
                    slot
                })
                .collect()
        };
        let constants = declared
            .iter()
            .map(|name| {
                let reg = self.alloc(ValueKind::Str);
                self.instructions.push(Instr::ConstStr {
                    dst: reg.reg,
                    value: name.clone(),
                    span,
                });
                reg
            })
            .collect::<Vec<_>>();
        let len = self.alloc(ValueKind::U64);
        let index = self.alloc(ValueKind::U64);
        let one = self.alloc(ValueKind::U64);
        let finished = self.alloc(ValueKind::Bool);
        let (head, body, next, done) = (
            self.alloc_label(),
            self.alloc_label(),
            self.alloc_label(),
            self.alloc_label(),
        );
        self.instructions.extend([
            Instr::ArrayLen {
                dst: len.reg,
                array: names.reg,
                span,
            },
            Instr::ConstU64 {
                dst: index.reg,
                value: 0,
                span,
            },
            Instr::ConstU64 {
                dst: one.reg,
                value: 1,
                span,
            },
            Instr::Jump { label: head, span },
            Instr::Label { label: head },
            Instr::EqU64 {
                dst: finished.reg,
                lhs: index.reg,
                rhs: len.reg,
                span,
            },
            Instr::Branch {
                cond: finished.reg,
                then_label: done,
                else_label: body,
                span,
            },
            Instr::Label { label: body },
        ]);
        let name = self.alloc(ValueKind::Str);
        let value = self.alloc(ValueKind::Any);
        self.instructions.extend([
            Instr::ArrayGet {
                dst: name.reg,
                array: names.reg,
                index: index.reg,
                span,
            },
            Instr::ArrayGet {
                dst: value.reg,
                array: values.reg,
                index: index.reg,
                span,
            },
        ]);
        for (slot, constant) in slots.iter().zip(&constants) {
            let same = self.alloc(ValueKind::Bool);
            let (matched, unmatched) = (self.alloc_label(), self.alloc_label());
            self.instructions.extend([
                Instr::StrEq {
                    dst: same.reg,
                    lhs: name.reg,
                    rhs: constant.reg,
                    span,
                },
                Instr::Branch {
                    cond: same.reg,
                    then_label: matched,
                    else_label: unmatched,
                    span,
                },
                Instr::Label { label: matched },
                Instr::Move {
                    dst: slot.reg,
                    src: value.reg,
                    span,
                },
                Instr::Jump { label: next, span },
                Instr::Label { label: unmatched },
            ]);
        }
        // An adapter passes every keyword of its signature, marking those
        // its caller left out: only a keyword actually passed is unknown.
        let absent = self.alloc(ValueKind::Bool);
        let unknown = self.alloc_label();
        self.instructions.extend([
            Instr::RuntimeCall {
                dst: absent.reg,
                op: RuntimeOp::IsKeywordAbsent,
                args: vec![value.reg],
                kind: ValueKind::Bool,
                span,
            },
            Instr::Branch {
                cond: absent.reg,
                then_label: next,
                else_label: unknown,
                span,
            },
            Instr::Label { label: unknown },
        ]);
        self.signal_unknown_keyword(name.reg, span)?;
        self.instructions.extend([
            Instr::Jump { label: next, span },
            Instr::Label { label: next },
            Instr::AddU64 {
                dst: index.reg,
                lhs: index.reg,
                rhs: one.reg,
                span,
            },
            Instr::Jump { label: head, span },
            Instr::Label { label: done },
        ]);
        Ok(slots)
    }

    /// Checks each union parameter `checks` names on entry, unless typing
    /// proved its check: its register is a boxed `<object>`, which neither
    /// the tape nor a callable thunk checks against the union.
    pub(super) fn check_union_entry(
        &mut self,
        checks: &[sem::EntryCheck],
        span: Span,
    ) -> Result<(), LowerError> {
        for check in checks {
            let sem::EntryTarget::Union(union) = check.target else {
                continue;
            };
            if self.proved(check.site) {
                self.record(check.site, CheckCodegen::Elided);
                continue;
            }
            let Some(value) = self
                .local_regs
                .get(check.param.0 as usize)
                .copied()
                .flatten()
            else {
                continue;
            };
            let union = self
                .module
                .union_type_object(union)
                .cloned()
                .ok_or_else(|| invalid_semantic("an entry check names no union"))?;
            let type_error = type_error_site(
                TypeErrorKind::Entry,
                union.clone(),
                check_site_name(self.site_owner, Some(check.site), span),
                span,
            );
            let checked = self.check_union(value, &union, type_error, span)?;
            self.set_local(check.param, checked)?;
        }
        Ok(())
    }

    /// Checks a closure's parameters on entry, unless typing proved a check:
    /// a closure is only ever entered through `call.indirect`, whose caller
    /// may not know its parameter classes or ranges; see [`entry_target`].
    pub(super) fn check_closure_entry(&mut self, closure: &sem::Closure) -> Result<(), LowerError> {
        for (index, local_id) in closure.params.iter().copied().enumerate() {
            let (reg, kind) = (self.params[index + 1].reg, self.params[index + 1].kind);
            let target = match closure.param_ranges.get(index).copied().flatten() {
                Some(range) if kind == ValueKind::I64 => sem::EntryTarget::Range(range),
                _ => match entry_target(kind) {
                    Some(target) => target,
                    None => continue,
                },
            };
            let site = closure
                .entry_checks
                .iter()
                .find(|check| check.param == local_id)
                .map(|check| check.site);
            if let Some(site) = site
                && self.proved(site)
            {
                self.record(site, CheckCodegen::Elided);
                continue;
            }
            let name = match (self.site_owner, site) {
                (Some(_), Some(_)) => check_site_name(self.site_owner, site, closure.span),
                _ => entry_site_name(&format!("closure#{}", closure.id.0), index),
            };
            let checked = entry_check(&mut self.code(), target, reg, kind, name, closure.span);
            self.next_reg = register_at(self.register_kinds.len());
            self.set_local(
                local_id,
                Value {
                    reg: checked,
                    kind,
                    reachable: true,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn lower_known_callable(
        &mut self,
        callable: sem::KnownCallable,
        span: Span,
    ) -> Result<Value, LowerError> {
        let (function, boxed, sig) = match callable {
            sem::KnownCallable::DirectFunction(function) => {
                let lowered = self
                    .ids
                    .function_closure_thunks
                    .get(function.0 as usize)
                    .and_then(|id| *id)
                    .ok_or_else(|| invalid_semantic("function closure thunk id is out of range"))?;
                let boxed = self
                    .ids
                    .function_boxed_thunks
                    .get(function.0 as usize)
                    .and_then(|id| *id)
                    .ok_or_else(|| invalid_semantic("function boxed thunk id is out of range"))?;
                let sig = self
                    .ids
                    .function_sigs
                    .get(function.0 as usize)
                    .copied()
                    .ok_or_else(|| invalid_semantic("function signature id is out of range"))?;
                // A value that takes keywords holds its keyword entry in its
                // typed entry's place ([`KEYWORD_SHAPE`]).
                let typed = self
                    .ids
                    .function_keyword_entries
                    .get(function.0 as usize)
                    .copied()
                    .flatten()
                    .unwrap_or(lowered);
                (typed, boxed, sig)
            }
            sem::KnownCallable::GenericFunction(generic) => {
                let lowered = self
                    .ids
                    .generic_closure_thunks
                    .get(generic.0 as usize)
                    .and_then(|id| *id)
                    .ok_or_else(|| invalid_semantic("generic closure thunk id is out of range"))?;
                let boxed = self
                    .ids
                    .generic_boxed_thunks
                    .get(generic.0 as usize)
                    .and_then(|id| *id)
                    .ok_or_else(|| invalid_semantic("generic boxed thunk id is out of range"))?;
                let sig = self
                    .ids
                    .generic_sigs
                    .get(generic.0 as usize)
                    .copied()
                    .ok_or_else(|| invalid_semantic("generic signature id is out of range"))?;
                let typed = self
                    .ids
                    .generic_keyword_entries
                    .get(generic.0 as usize)
                    .copied()
                    .flatten()
                    .unwrap_or(lowered);
                (typed, boxed, sig)
            }
        };
        self.emit_callable_new(function, BoxedEntry::Function(boxed), sig, &[], span)
    }

    pub(super) fn lower_closure_value(
        &mut self,
        closure: sem::ClosureId,
        captures: &[sem::Capture],
        span: Span,
    ) -> Result<Value, LowerError> {
        let function = self
            .ids
            .closures
            .get(closure.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("closure id is out of range"))?;
        let sig = self
            .ids
            .closure_sigs
            .get(closure.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("closure signature id is out of range"))?;
        let mut capture_regs = Vec::with_capacity(captures.len());
        for capture in captures {
            let value = self
                .local_regs
                .get(capture.source.0 as usize)
                .and_then(|value| *value)
                .ok_or_else(|| invalid_semantic("captured local was read before assignment"))?;
            // A copy of a local that is assigned would go stale: sem shares
            // every local a closure refers to and `:=` assigns.
            if !capture.shared
                && self
                    .current_local(capture.source)
                    .is_some_and(|local| local.assigned)
            {
                return Err(invalid_semantic(
                    "a closure captures an assigned local that is not shared",
                ));
            }
            // A shared local's capture is its cell.
            let value = if capture.shared {
                value
            } else {
                self.coerce_value(value, self.value_kind(capture.kind)?, span)?
            };
            capture_regs.push(value.reg);
        }
        // A restart guard is never a callable value: the handler search
        // calls its closure directly.
        match self
            .ids
            .closure_boxed
            .get(closure.0 as usize)
            .copied()
            .flatten()
        {
            Some(boxed) => self.emit_callable_new(
                function,
                BoxedEntry::Function(boxed),
                sig,
                &capture_regs,
                span,
            ),
            None => {
                let result = self.alloc(ValueKind::Entry);
                self.instructions.push(Instr::ClosureNew {
                    dst: result.reg,
                    function,
                    captures: capture_regs,
                    span,
                });
                Ok(result)
            }
        }
    }

    /// Makes a callable value of signature `sig` whose typed entry is
    /// `typed` over `captures` ([`Instr::CallableNew`]).
    pub(super) fn emit_callable_new(
        &mut self,
        typed: FunctionId,
        boxed: BoxedEntry,
        sig: CallableSigId,
        captures: &[Reg],
        span: Span,
    ) -> Result<Value, LowerError> {
        let signature = self
            .ids
            .call_sigs
            .get(sig.0 as usize)
            .ok_or_else(|| invalid_semantic("callable signature id is out of range"))?;
        let shape = callable_shape(
            &self.ids.call_sigs,
            &signature.params,
            &signature.keywords,
            signature.rest,
            &signature.rets,
        );
        let result = self.alloc(ValueKind::Closure(Some(sig)));
        self.proven_callables.push(result.reg);
        self.instructions.push(Instr::CallableNew {
            dst: result.reg,
            typed,
            boxed,
            shape,
            captures: captures.to_vec(),
            span,
        });
        Ok(result)
    }

    /// Opens the callable value `callable`: its typed entry, its boxed entry
    /// and its shape, those of them `wanted` asks for. A register whose
    /// shape the tape knows is opened in place; any other through
    /// [`FunctionKind::CallableParts`], whose parameter contract proves it.
    pub(super) fn open_callable(
        &mut self,
        callable: Reg,
        wanted: [bool; 3],
        span: Span,
    ) -> [Option<Value>; 3] {
        let kinds = [ValueKind::Entry, ValueKind::Entry, ValueKind::U64];
        if self.callable_shape_known(callable) {
            let parts = [0, 1, 2].map(|index| wanted[index].then(|| self.alloc(kinds[index])));
            self.instructions.push(Instr::OpenCallable {
                typed: parts[0].map(|part| part.reg),
                boxed: parts[1].map(|part| part.reg),
                shape: parts[2].map(|part| part.reg),
                callable,
                span,
            });
            return parts;
        }
        let parts = kinds.map(|kind| self.alloc(kind));
        self.instructions.push(Instr::Call {
            dsts: parts.iter().map(|part| part.reg).collect(),
            callee: self.ids.callable_parts.unwrap_or(FunctionId(u32::MAX)),
            args: vec![callable],
            span,
        });
        [0, 1, 2].map(|index| wanted[index].then_some(parts[index]))
    }

    /// Gives `value`, a callable from untyped code, the typed entry `sig`
    /// promises: a callable value whose typed entry is `sig`'s adapter
    /// ([`Lowering::lower_adapter`]) over `value`'s boxed entry, which it
    /// shares. This is where an untyped callable enters typed code, so
    /// typed calls through it check what they rely on there.
    pub(super) fn adapt(
        &mut self,
        value: Value,
        sig: CallableSigId,
        span: Span,
    ) -> Result<Value, LowerError> {
        let adapter = self
            .ids
            .adapters
            .iter()
            .find(|(adapted, _)| *adapted == sig)
            .map(|(_, adapter)| *adapter)
            .ok_or_else(|| {
                invalid_semantic("a typed callable entering from untyped code has no adapter")
            })?;
        let keywords = self
            .ids
            .call_sigs
            .get(sig.0 as usize)
            .is_some_and(|signature| !signature.keywords.is_empty());
        let [typed, Some(boxed), Some(shape)] =
            self.open_callable(value.reg, [keywords, true, true], span)
        else {
            return Err(invalid_semantic(
                "opening a callable dropped its boxed entry",
            ));
        };
        // An adapter keeps the results its signature declares of those the
        // value returns, which its shape counts. One for a signature with
        // keywords also passes them on to the value's keyword entry, when
        // its shape says it has one.
        let captures = match typed {
            Some(typed) => vec![boxed.reg, typed.reg, shape.reg],
            None => vec![boxed.reg, shape.reg],
        };
        let boxed = BoxedEntry::Shared {
            entry: boxed.reg,
            shape: shape.reg,
        };
        self.emit_callable_new(adapter, boxed, sig, &captures, span)
    }

    /// Calls the callable value `callable` with `args`, each first taken at
    /// its `arg_kinds` kind, and returns its results at `result_kinds`.
    ///
    /// A known generic sends ([`Self::lower_known_generic_call`]), and a
    /// block's body calls its own exit procedure as the exit it makes
    /// ([`Self::lower_exit_call`]). A callable of a known signature is
    /// called through its typed entry ([`Self::call_typed_entry`]), and an
    /// untyped one through whichever entry the call's shape picks
    /// ([`Self::call_untyped`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_callable_results(
        &mut self,
        callable: &sem::Expr,
        args: &[sem::Expr],
        arguments: sem::CallArguments,
        arg_kinds: &[sem::ValueKind],
        keywords: &[String],
        result_kinds: &[sem::ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        // `apply` calls the value with the elements of one vector.
        if arguments == sem::CallArguments::Spread {
            let [vector] = args else {
                return Err(invalid_semantic("apply's call takes one vector"));
            };
            let callee = self.lower_expr(callable)?;
            let vector = self.lower_expr(vector)?;
            let kinds = self.value_kinds(result_kinds)?;
            return self.call_spread(callee, vector, &kinds, span);
        }
        // A generic that takes keywords is called through its typed entry,
        // which fills the defaults of those passed as `$unsupplied`.
        if let sem::ValueKind::KnownCallable(sem::KnownCallable::GenericFunction(generic)) =
            self.module.expr_kind(callable)
            && keywords.is_empty()
        {
            return self.lower_known_generic_call(callable, generic, args, result_kinds, span);
        }
        if let Some(exit) = self.bound_exit(callable) {
            return self.lower_exit_call(exit, args, arg_kinds, result_kinds, span);
        }
        let callee = self.lower_expr(callable)?;
        let mut values = Vec::with_capacity(args.len());
        for (arg, expected) in args.iter().zip(arg_kinds) {
            let value = self.lower_expr(arg)?;
            let expected = self.value_kind(*expected)?;
            values.push(self.coerce_value(value, expected, arg.span())?);
        }
        let kinds = self.value_kinds(result_kinds)?;
        // Sem passes a typed callable its signature's kinds and every
        // keyword of it, in declaration order; a call of any other shape is
        // an untyped call's, whatever the value is known to be here.
        let arg_kinds = values.iter().map(|value| value.kind).collect::<Vec<_>>();
        let typed_keywords = |sig: CallableSigId| {
            self.ids
                .call_sigs
                .get(sig.0 as usize)
                .is_some_and(|signature| {
                    signature.params.len() == arg_kinds.len()
                        && signature
                            .params
                            .iter()
                            .zip(&arg_kinds)
                            .all(|(param, actual)| typed_arg_fits(*param, *actual))
                        && signature.keywords.len() == keywords.len()
                        && signature
                            .keywords
                            .iter()
                            .zip(keywords)
                            .all(|(declared, passed)| declared.name == *passed)
                })
        };
        // A value taking `#rest` is called typed only when sem made the
        // vector of the arguments after the required ones.
        let rest = |sig: CallableSigId| {
            self.ids
                .call_sigs
                .get(sig.0 as usize)
                .is_some_and(|signature| signature.rest)
        };
        match callee.kind {
            ValueKind::Closure(Some(sig))
                if typed_keywords(sig) && rest(sig) == (arguments == sem::CallArguments::Rest) =>
            {
                self.call_typed_entry(callee, values, sig, &kinds, span)
            }
            _ if arguments == sem::CallArguments::Rest => Err(invalid_semantic(
                "a call making a #rest vector targets no value taking #rest",
            )),
            ValueKind::Closure(_) => self.call_untyped(callee, values, keywords, &kinds, span),
            _ => Err(invalid_semantic(
                "callable call target is not a callable value",
            )),
        }
    }

    /// Calls `callee` with the elements of `vector`, a `<vector>`, as its
    /// arguments, and returns its results at `kinds`: `apply`'s call, as
    /// Dylan's spreads its last argument. It crosses under the boxed
    /// callable ABI, since the elements are boxed `<object>`s: a value
    /// taking `#rest` ([`REST_SHAPE`]) gets the vector itself, and any
    /// other value as many arguments as it takes, read from the vector. The
    /// count is tested against the value's when lowering knows its
    /// signature, and otherwise against each count a callable value of
    /// this program takes; a vector of another size signals
    /// `<argument-count-error>`.
    pub(super) fn call_spread(
        &mut self,
        callee: Value,
        vector: Value,
        kinds: &[ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let results = kinds
            .iter()
            .map(|kind| self.alloc(*kind))
            .collect::<Vec<_>>();
        let [_, Some(boxed_entry), Some(shape)] =
            self.open_callable(callee.reg, [false, true, true], span)
        else {
            return Err(invalid_semantic("opening a callable dropped a part"));
        };
        let vector_kind = self.vector_kind()?;
        let vector = self.coerce_value(vector, vector_kind, span)?;
        let count = self.alloc(ValueKind::I64);
        self.instructions.push(Instr::RuntimeCall {
            dst: count.reg,
            op: RuntimeOp::CollectionSize,
            args: vec![vector.reg],
            kind: ValueKind::I64,
            span,
        });
        let boxed_results = kinds
            .iter()
            .map(|_| self.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        let known = match callee.kind {
            ValueKind::Closure(Some(sig)) if self.made_here(callee.reg) => {
                self.ids.call_sigs.get(sig.0 as usize).cloned()
            }
            _ => None,
        };
        let join = self.alloc_label();
        match known {
            // The tape knows a value of known signature, and checks that a
            // call expects exactly the results it returns.
            Some(signature) if signature.rest => {
                self.call_entry_returning(
                    boxed_entry,
                    &[count, vector],
                    &boxed_results,
                    signature.rets.len(),
                    span,
                );
                self.instructions.push(Instr::Jump { label: join, span });
            }
            Some(signature) => {
                let takes = signature.params.len() - signature.keywords.len();
                self.spread_counts(
                    (boxed_entry, shape),
                    vector,
                    count,
                    &[takes],
                    (&boxed_results, Some(signature.rets.len())),
                    join,
                    span,
                )?;
            }
            None => {
                if self.ids.rest_values {
                    let (rest, each) = (self.alloc_label(), self.alloc_label());
                    self.branch_on_rest_shape(shape, rest, each, span);
                    self.instructions.push(Instr::Label { label: rest });
                    self.call_entry_keeping(
                        boxed_entry,
                        &[count, vector],
                        &boxed_results,
                        Some(shape),
                        span,
                    );
                    self.instructions.extend([
                        Instr::Jump { label: join, span },
                        Instr::Label { label: each },
                    ]);
                }
                let counts = self.boxed_argument_counts();
                self.spread_counts(
                    (boxed_entry, shape),
                    vector,
                    count,
                    &counts,
                    (&boxed_results, None),
                    join,
                    span,
                )?;
            }
        }
        self.instructions.push(Instr::Label { label: join });
        self.move_unboxed_results(&results, boxed_results, span)?;
        Ok(results)
    }

    /// Whether the typed entry of some callable value of this program may
    /// have the call shape `shape`.
    pub(super) fn shape_taken(&self, shape: u64) -> bool {
        self.ids.call_sigs.iter().any(|signature| {
            callable_shape(
                &self.ids.call_sigs,
                &signature.params,
                &signature.keywords,
                signature.rest,
                &signature.rets,
            ) == shape
        })
    }

    /// The numbers of arguments the boxed entries of this program's
    /// callable values take, in increasing order: every count `apply`
    /// through an untyped value tests for. A value taking `#rest` takes
    /// them in a vector instead.
    pub(super) fn boxed_argument_counts(&self) -> Vec<usize> {
        let mut counts = self
            .ids
            .call_sigs
            .iter()
            .filter(|signature| !signature.rest)
            .map(|signature| signature.params.len() - signature.keywords.len())
            .collect::<Vec<_>>();
        counts.sort_unstable();
        counts.dedup();
        counts
    }

    /// For each of `counts`, calls `boxed_entry` with that many elements
    /// of `vector` when it has that many (`count`), into `results`, then
    /// jumps to `join`; a vector of any other size signals
    /// `<argument-count-error>`. `returned` is how many results the value
    /// returns, when lowering knows; otherwise the shape says.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spread_counts(
        &mut self,
        (boxed_entry, shape): (Value, Value),
        vector: Value,
        count: Value,
        counts: &[usize],
        (results, returned): (&[Value], Option<usize>),
        join: LabelId,
        span: Span,
    ) -> Result<(), LowerError> {
        for takes in counts {
            let (expected, same) = (self.const_i64(*takes, span), self.alloc(ValueKind::Bool));
            let (call, next) = (self.alloc_label(), self.alloc_label());
            self.instructions.extend([
                Instr::I64Compare {
                    dst: same.reg,
                    op: sem::CompareOp::Eq,
                    lhs: count.reg,
                    rhs: expected.reg,
                    span,
                },
                Instr::Branch {
                    cond: same.reg,
                    then_label: call,
                    else_label: next,
                    span,
                },
                Instr::Label { label: call },
            ]);
            let wired = (0..*takes)
                .map(|index| self.vector_element(vector, index, span))
                .collect::<Vec<_>>();
            match returned {
                Some(returned) => {
                    self.call_entry_returning(boxed_entry, &wired, results, returned, span);
                }
                None => self.call_entry_keeping(boxed_entry, &wired, results, Some(shape), span),
            }
            self.instructions.extend([
                Instr::Jump { label: join, span },
                Instr::Label { label: next },
            ]);
        }
        self.signal_argument_count(shape, count, results, span)
    }

    /// Calls `callee`, a callable value of signature `sig`, through its
    /// typed entry, with `args` at their kinds, and returns its results at
    /// `kinds`. Static typing and the adapters at the places untyped
    /// callables enter typed code ([`Self::adapt`]) make the entry's
    /// signature agree with `sig`.
    pub(super) fn call_typed_entry(
        &mut self,
        callee: Value,
        args: Vec<Value>,
        sig: CallableSigId,
        kinds: &[ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let signature = self
            .ids
            .call_sigs
            .get(sig.0 as usize)
            .cloned()
            .ok_or_else(|| invalid_semantic("callable signature id is out of range"))?;
        if !signature.keywords.is_empty() {
            return self.call_keyword_entry(callee, args, sig, &signature, kinds, span);
        }
        let mut regs = Vec::with_capacity(args.len());
        for (arg, kind) in args.into_iter().zip(&signature.params) {
            regs.push(self.coerce_value(arg, *kind, span)?.reg);
        }
        let [Some(entry), _, _] = self.open_callable(callee.reg, [true, false, false], span) else {
            return Err(invalid_semantic(
                "opening a callable dropped its typed entry",
            ));
        };
        let results = signature
            .rets
            .iter()
            .map(|kind| self.alloc(*kind))
            .collect::<Vec<_>>();
        self.instructions.push(Instr::CallIndirect {
            dsts: results.iter().map(|result| result.reg).collect(),
            callee: entry.reg,
            args: regs,
            arg_kinds: signature.params,
            rets: signature.rets,
            span,
        });
        for result in &results {
            if matches!(result.kind, ValueKind::Closure(_)) {
                self.proven_callables.push(result.reg);
            }
        }
        results
            .into_iter()
            .zip(kinds)
            .map(|(result, kind)| self.coerce_value(result, *kind, span))
            .collect()
    }

    /// Calls `callee`, a callable value whose signature `signature` has
    /// keywords, through the keyword entry in its typed entry's place
    /// ([`KEYWORD_SHAPE`]): `args` are its required arguments, then one per
    /// keyword, in declaration order. The arguments cross boxed, the
    /// keywords in a keyword tail, and each result is checked back to its
    /// kind, as an adapter's are.
    pub(super) fn call_keyword_entry(
        &mut self,
        callee: Value,
        mut args: Vec<Value>,
        sig: CallableSigId,
        signature: &CallableSignature,
        kinds: &[ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let keyword_values = args.split_off(args.len().saturating_sub(signature.keywords.len()));
        let mut wired = Vec::with_capacity(args.len() + 2);
        for arg in args {
            wired.push(self.wire_value(arg, span)?);
        }
        let mut boxed_values = Vec::with_capacity(keyword_values.len());
        for value in keyword_values {
            boxed_values.push(self.wire_value(value, span)?);
        }
        let names = signature
            .keywords
            .iter()
            .map(|keyword| keyword.name.clone())
            .collect::<Vec<_>>();
        let [Some(entry), _, _] = self.open_callable(callee.reg, [true, false, false], span) else {
            return Err(invalid_semantic(
                "opening a callable dropped its typed entry",
            ));
        };
        let (tail_names, tail_values) = self.keyword_tail(&names, &boxed_values, span);
        wired.extend([tail_names, tail_values]);
        let boxed_results = signature
            .rets
            .iter()
            .map(|_| self.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        self.call_entry(entry, &wired, &boxed_results, span);
        let label = signature_label(self.module, &self.ids.call_sigs, sig);
        let mut results = Vec::with_capacity(boxed_results.len());
        for (index, ((result, declared), kind)) in boxed_results
            .into_iter()
            .zip(&signature.rets)
            .zip(kinds)
            .enumerate()
        {
            let site = entry_site_name(&label, index);
            let declared = match declared {
                ValueKind::Object(Some(_)) => ValueKind::Object(Some(sem::OBJECT_CLASS_ID)),
                declared => *declared,
            };
            let checked = self.unwire(result, declared, None, &site, span)?;
            results.push(self.coerce_value(checked, *kind, span)?);
        }
        Ok(results)
    }

    /// Calls `callee`, an untyped callable value, with `args` at their
    /// kinds, and returns its results at `kinds`.
    ///
    /// When the value's typed entry has exactly this call's shape
    /// ([`callable_shape`]), the call is a typed one. Otherwise it crosses
    /// under the boxed callable ABI ([`BOXED_WIRE`]): the arguments are
    /// boxed, the boxed entry checks and unboxes what the callee relies on,
    /// and each result comes back boxed and is unboxed to the kind the call
    /// site takes, a number or boolean of another kind signalling a
    /// `type-error.cast` here. Sem casts a class result itself, at a site
    /// typing classifies.
    pub(super) fn call_untyped(
        &mut self,
        callee: Value,
        mut args: Vec<Value>,
        keywords: &[String],
        kinds: &[ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        if !keywords.is_empty() {
            return self.call_untyped_keywords(callee, args, keywords, kinds, span);
        }
        let results = kinds
            .iter()
            .map(|kind| self.alloc(*kind))
            .collect::<Vec<_>>();
        let arg_kinds = args.iter().map(|arg| arg.kind).collect::<Vec<_>>();
        let shape = callable_shape(&self.ids.call_sigs, &arg_kinds, &[], false, kinds);
        // A value whose signature lowering knows has a shape known here
        // too, and the tape checks a call of its typed entry against it.
        let known = match callee.kind {
            ValueKind::Closure(Some(sig)) => {
                self.ids.call_sigs.get(sig.0 as usize).map(|signature| {
                    callable_shape(
                        &self.ids.call_sigs,
                        &signature.params,
                        &signature.keywords,
                        signature.rest,
                        &signature.rets,
                    ) == shape
                })
            }
            _ => None,
        };
        let join = self.alloc_label();
        match known {
            Some(true) => {
                let [Some(typed_entry), _, _] =
                    self.open_callable(callee.reg, [true, false, false], span)
                else {
                    return Err(invalid_semantic(
                        "opening a callable dropped its typed entry",
                    ));
                };
                self.instructions.push(Instr::CallIndirect {
                    dsts: results.iter().map(|result| result.reg).collect(),
                    callee: typed_entry.reg,
                    args: args.iter().map(|arg| arg.reg).collect(),
                    arg_kinds,
                    rets: kinds.to_vec(),
                    span,
                });
                return Ok(results);
            }
            Some(false) => {}
            // No value of this program has a typed entry of this call's
            // shape, so the boxed entry takes every call; the tape refuses
            // a call no value it may hold could take.
            None if !self.shape_taken(shape) => {}
            None => {
                let [Some(typed_entry), _, Some(actual)] =
                    self.open_callable(callee.reg, [true, false, true], span)
                else {
                    return Err(invalid_semantic("opening a callable dropped a part"));
                };
                let (expected, same) = (self.alloc(ValueKind::U64), self.alloc(ValueKind::Bool));
                let (typed, boxed) = (self.alloc_label(), self.alloc_label());
                self.instructions.extend([
                    Instr::ConstU64 {
                        dst: expected.reg,
                        value: shape,
                        span,
                    },
                    Instr::EqU64 {
                        dst: same.reg,
                        lhs: actual.reg,
                        rhs: expected.reg,
                        span,
                    },
                    Instr::Branch {
                        cond: same.reg,
                        then_label: typed,
                        else_label: boxed,
                        span,
                    },
                    Instr::Label { label: typed },
                    Instr::CallIndirect {
                        dsts: results.iter().map(|result| result.reg).collect(),
                        callee: typed_entry.reg,
                        args: args.iter().map(|arg| arg.reg).collect(),
                        arg_kinds: arg_kinds.clone(),
                        rets: kinds.to_vec(),
                        span,
                    },
                    Instr::Jump { label: join, span },
                    Instr::Label { label: boxed },
                ]);
            }
        }
        // A call passing no keywords takes the plain boxed callable ABI,
        // whatever the value takes, once its shape says it takes as many
        // arguments as the call passes, its arguments in a vector for a
        // value taking `#rest`.
        let [_, Some(boxed_entry), Some(shape)] =
            self.open_callable(callee.reg, [false, true, true], span)
        else {
            return Err(invalid_semantic(
                "opening a callable dropped its boxed entry",
            ));
        };
        let mut wired = Vec::with_capacity(args.len());
        for arg in args.drain(..) {
            wired.push(self.wire_value(arg, span)?);
        }
        let boxed_results = kinds
            .iter()
            .map(|_| self.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        let rest = self.known_rest(callee);
        self.call_boxed_entry((boxed_entry, shape, rest), &wired, &boxed_results, span)?;
        self.move_unboxed_results(&results, boxed_results, span)?;
        self.instructions.extend([
            Instr::Jump { label: join, span },
            Instr::Label { label: join },
        ]);
        Ok(results)
    }

    /// Calls `callee`, an untyped callable value, with `args` whose last
    /// `keywords.len()` pass `keywords`: with a keyword tail when the value
    /// takes keywords ([`BodyLowering::call_boxed`]).
    pub(super) fn call_untyped_keywords(
        &mut self,
        callee: Value,
        mut args: Vec<Value>,
        keywords: &[String],
        kinds: &[ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let results = kinds
            .iter()
            .map(|kind| self.alloc(*kind))
            .collect::<Vec<_>>();
        let keyword_values = args.split_off(args.len().saturating_sub(keywords.len()));
        let known = match callee.kind {
            ValueKind::Closure(Some(sig)) => self
                .ids
                .call_sigs
                .get(sig.0 as usize)
                .map(|signature| !signature.keywords.is_empty()),
            _ => None,
        };
        // The shape says how many arguments the value takes, which the
        // call tests whatever lowering knows of the value.
        let [Some(keyword_entry), Some(boxed_entry), Some(shape)] =
            self.open_callable(callee.reg, [true, true, true], span)
        else {
            return Err(invalid_semantic("opening a callable dropped a part"));
        };
        let takes = known.map_or(TakesKeywords::Shape, TakesKeywords::Known);
        let mut wired = Vec::with_capacity(args.len());
        for arg in args {
            wired.push(self.wire_value(arg, span)?);
        }
        let mut boxed_values = Vec::with_capacity(keyword_values.len());
        for value in keyword_values {
            boxed_values.push(self.wire_value(value, span)?);
        }
        let boxed_results = kinds
            .iter()
            .map(|_| self.alloc(BOXED_WIRE))
            .collect::<Vec<_>>();
        let rest = self.known_rest(callee);
        self.call_boxed(
            [boxed_entry, keyword_entry],
            (shape, rest),
            takes,
            &wired,
            keywords,
            &boxed_values,
            &boxed_results,
            span,
        )?;
        self.move_unboxed_results(&results, boxed_results, span)?;
        Ok(results)
    }

    /// Moves each of `boxed_results`, unboxed to its kind, into `results`.
    pub(super) fn move_unboxed_results(
        &mut self,
        results: &[Value],
        boxed_results: Vec<Value>,
        span: Span,
    ) -> Result<(), LowerError> {
        for (result, boxed_result) in results.iter().zip(boxed_results) {
            let value = self.coerce_value(boxed_result, result.kind, span)?;
            self.note_callable_move(result.reg, value.reg);
            self.instructions.push(Instr::Move {
                dst: result.reg,
                src: value.reg,
                span,
            });
        }
        Ok(())
    }

    /// The exit point `callable` names, when it is the local a `block`
    /// whose body this is binds its exit procedure to.
    pub(super) fn bound_exit(&self, callable: &sem::Expr) -> Option<BoundExit> {
        let sem::Expr::Local { local, .. } = callable else {
            return None;
        };
        self.exits
            .iter()
            .rev()
            .find(|(bound, _)| bound == local)
            .map(|(_, exit)| *exit)
    }

    /// Lowers a call of the exit procedure of a block whose body this is,
    /// named by its local, as the exit it makes: the exit procedure's own
    /// code ([`Lowering::lower_exit_thunk`]) inline, with the values at the
    /// block's kinds sem already checked them against, rather than an
    /// indirect call of it. The call never returns, so its results are
    /// unreachable registers nothing writes.
    pub(super) fn lower_exit_call(
        &mut self,
        exit: BoundExit,
        args: &[sem::Expr],
        arg_kinds: &[sem::ValueKind],
        result_kinds: &[sem::ValueKind],
        span: Span,
    ) -> Result<Vec<Value>, LowerError> {
        let mut payload = vec![exit.token.reg];
        for (arg, expected) in args.iter().zip(arg_kinds) {
            let value = self.lower_expr(arg)?;
            let expected = self.value_kind(*expected)?;
            payload.push(self.coerce_value(value, expected, arg.span())?.reg);
        }
        let after = self.alloc_label();
        self.instructions.extend([
            Instr::CheckExit {
                token: exit.token.reg,
                span,
            },
            Instr::Throw {
                tag: ControlTag::Exit(exit.signature),
                payload,
                span,
            },
            // Code after the exit starts at a label nothing jumps to.
            Instr::Label { label: after },
        ]);
        self.value_kinds(result_kinds)?
            .into_iter()
            .map(|kind| {
                Ok(Value {
                    reachable: false,
                    ..self.alloc(kind)
                })
            })
            .collect()
    }
}
