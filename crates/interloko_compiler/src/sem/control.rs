//! Control flow, loops, `for` planning, arithmetic/comparisons, and assignments.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::ast;
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::{AstNodeId, DefinitionId, DefinitionKind};
use crate::promotion;
use crate::syntax::{self, Span};
use interloko_model::types::IntRange;

use super::*;

/// Where in a conditional an arm lowered to nested [`Expr::If`]s was
/// written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Conditional {
    /// The first arm of `if (test) body elseif … else body end`.
    If,
    /// A later arm of an `if`: `elseif (test) body`.
    Elseif,
    /// An arm of `case test => body; … otherwise => body end`.
    Case,
    /// An arm of `select (target) key, key => body; … end`.
    Select,
}

impl Conditional {
    /// The arms after this one.
    const fn rest(self) -> Self {
        match self {
            Self::If | Self::Elseif => Self::Elseif,
            Self::Case => Self::Case,
            Self::Select => Self::Select,
        }
    }

    /// The keyword that opens the whole conditional.
    const fn construct(self) -> &'static str {
        match self {
            Self::If | Self::Elseif => "if",
            Self::Case => "case",
            Self::Select => "select",
        }
    }
}

/// One arm of a conditional being lowered: its test and its body.
#[derive(Clone, Copy)]
pub(super) struct ArmRef<'a> {
    test: ArmTest<'a>,
    body: &'a ast::Block,
    span: Span,
}

/// How an arm of a conditional tests whether it runs.
#[derive(Clone, Copy)]
pub(super) enum ArmTest<'a> {
    /// A written test: any value, true unless it is `#f`.
    Expr(&'a ast::Expr),
    /// A test already lowered, such as the left operand of `|`.
    Lowered(&'a Expr),
    /// A `select` arm's keys, matched against the target in turn.
    Keys(&'a [ast::Expr]),
}

pub(super) fn arm_refs(arms: &[ast::CondArm]) -> Vec<ArmRef<'_>> {
    arms.iter()
        .map(|arm| ArmRef {
            test: ArmTest::Expr(&arm.test),
            body: &arm.body,
            span: arm.span,
        })
        .collect()
}

/// How a `select`'s keys match its target: `target == key`, or
/// `callee(target, key)` with `by`.
pub(super) struct SelectMatcher {
    id: AstNodeId,
    /// Reads the target: a local, a literal, or the hidden target local.
    target: ast::Expr,
    /// The `by` test's name, or the hidden local holding it.
    callee: Option<String>,
}

/// The hidden local a `select` binds its target to when the target is not
/// already a local, suffixed with where the `select` starts. Its name has a
/// space, so source cannot name it.
pub(super) const SELECT_TARGET_LOCAL: &str = "select target";

/// The hidden local `a | b` binds `a`'s value to, when it is not a
/// `<boolean>` or a name, suffixed with where the expression starts; the
/// value is answered when it is true.
pub(super) const OR_VALUE_LOCAL: &str = "or value";

/// The hidden local a `select` binds a `by` test that is not a name to.
pub(super) const SELECT_TEST_LOCAL: &str = "select test";

/// The refinement `boxed == literal` proves where it is true: a boxed
/// `<object>` local identical to an integer or boolean literal holds that
/// scalar, so it unboxes.
pub(super) fn identical_refinement(lhs: &Expr, rhs: &Expr) -> Option<Refinement> {
    [(lhs, rhs), (rhs, lhs)]
        .into_iter()
        .find_map(|(value, literal)| {
            let Expr::Local {
                local,
                result_kind: ValueKind::Any,
                ..
            } = value
            else {
                return None;
            };
            let kind = match literal {
                Expr::ConstI64 { .. }
                | Expr::Const32 {
                    value: Number32::I32(_) | Number32::U32(_),
                    ..
                } => ValueKind::I64,
                Expr::ConstBool { .. } => ValueKind::Bool,
                Expr::ConstChar { .. } => ValueKind::Char,
                _ => return None,
            };
            Some(Refinement {
                local: *local,
                kind,
            })
        })
}

impl Lowering {
    /// Lets a diverging `signal` take the result kinds of its sibling.
    ///
    /// A signal never produces a value, so this only removes a spurious
    /// mismatch between, say, an `if` branch that signals and one that
    /// returns a float.
    /// Widens `if` branches of different integer types to `<integer>`, the
    /// type that holds both, so neither branch is truncated or rejected.
    pub(super) fn join_integer_branches(&self, lhs: &mut Expr, rhs: &mut Expr) {
        let (Some(lhs_kind), Some(rhs_kind)) = (
            NumericKind::of(self.expr_kind(lhs)),
            NumericKind::of(self.expr_kind(rhs)),
        ) else {
            return;
        };
        if lhs_kind == rhs_kind || !lhs_kind.is_integer() || !rhs_kind.is_integer() {
            return;
        }
        for (branch, kind) in [(lhs, lhs_kind), (rhs, rhs_kind)] {
            let expr = core::mem::replace(
                branch,
                Expr::Error {
                    span: branch.span(),
                },
            );
            *branch = promote_operand(expr, kind, NumericKind::Integer);
        }
    }

    /// Lowers the arms of an `if` or `case` to nested [`Expr::If`]s.
    ///
    /// Each arm's test guards its body, and the rest of the chain is the
    /// false branch, so a later test and body see everything the earlier
    /// tests ruled out, exactly as nested `if`s do. The chain's value is the
    /// join of its bodies. Without a default body (`else` or `otherwise`) the
    /// chain produces no values: each arm's values are discarded, and using
    /// the chain where a value is expected is a type error there. Where no
    /// values are expected, such as in a statement, each arm's are discarded
    /// too, so arms that would not join are no error.
    #[expect(
        clippy::too_many_arguments,
        reason = "a conditional's written parts, plus how a select matches its keys"
    )]
    pub(super) fn lower_conditional(
        &mut self,
        ctx: &mut FunctionContext,
        form: Conditional,
        arms: &[ArmRef<'_>],
        default: Option<&ast::Block>,
        span: Span,
        expected_results: Option<&[ValueKind]>,
        matcher: Option<&SelectMatcher>,
    ) -> Expr {
        // Where no values are expected, each arm's are discarded, so the
        // arms need not agree, as in Dylan.
        let discarded = expected_results.is_some_and(<[ValueKind]>::is_empty);
        let Some((arm, rest)) = arms.split_first() else {
            return match default {
                Some(body) if discarded => {
                    let body = self.lower_body_expr(ctx, body, effect_expectation(&body.result));
                    discard_values(self, body)
                }
                Some(body) => self.lower_body_expr(ctx, body, expected_results),
                None => no_values(Span::new(span.end, span.end)),
            };
        };
        // An arm whose values are discarded is lowered as a statement is.
        let arm_expected = if discarded {
            effect_expectation(&arm.body.result)
        } else if default.is_some() {
            expected_results
        } else {
            None
        };
        let condition = match (arm.test, matcher) {
            (ArmTest::Keys(keys), Some(matcher)) => {
                self.lower_key_tests(ctx, matcher, keys, arm.span)
            }
            (ArmTest::Expr(test), _) => {
                let condition = self.lower_expr(ctx, test);
                self.lower_test(condition)
            }
            (ArmTest::Lowered(test), _) => self.lower_test(test.clone()),
            (ArmTest::Keys(_), None) => Expr::Error { span: arm.span },
        };
        // A body that assigns the local may store any value of its declared
        // type, so the test no longer describes it there.
        let refinement = self
            .true_branch_refinement(&condition)
            .filter(|refinement| {
                // A shared local may change in any call that runs a closure,
                // so no test describes it for a whole arm.
                ctx.locals
                    .get(refinement.local.0 as usize)
                    .is_none_or(|local| !local.shared && !arm.body.assigns(&local.name))
            });
        let previous_kind =
            refinement.and_then(|refinement| ctx.refine_local(refinement.local, refinement.kind));
        let mut then_branch = self.lower_body_expr(ctx, arm.body, arm_expected);
        if let (Some(refinement), Some(previous_kind)) = (refinement, previous_kind) {
            let _ = ctx.refine_local(refinement.local, previous_kind);
        }
        let rest_start = rest.first().map_or(arm.span.end, |next| next.span.start);
        let mut else_branch = self.lower_conditional(
            ctx,
            form.rest(),
            rest,
            default,
            Span::new(rest_start, span.end),
            expected_results,
            matcher,
        );
        if default.is_none() || discarded {
            then_branch = discard_values(self, then_branch);
        }
        self.adopt_divergent_kinds(&mut then_branch, &else_branch);
        self.adopt_divergent_kinds(&mut else_branch, &then_branch);
        // Arms of different counts keep as many values as every arm has,
        // or as many as are expected, as a single-value position keeps the
        // first of several.
        let then_count = self.expr_kinds(&then_branch).len();
        let else_count = self.expr_kinds(&else_branch).len();
        if then_count != else_count && then_count > 0 && else_count > 0 {
            // A body whose values are discarded keeps them all until then.
            let count = expected_results
                .map(<[ValueKind]>::len)
                .filter(|expected| *expected > 0)
                .map_or_else(
                    || then_count.min(else_count),
                    |expected| expected.min(then_count).min(else_count),
                );
            then_branch = self.take_values(ctx, then_branch, count);
            else_branch = self.take_values(ctx, else_branch, count);
        }
        self.join_integer_branches(&mut then_branch, &mut else_branch);
        let then_kinds = self.expr_kinds(&then_branch);
        let else_kinds = self.expr_kinds(&else_branch);
        if self.join_arm_kinds(&then_kinds, &else_kinds).is_none()
            && !result_kinds_contain_error(&then_kinds)
            && !result_kinds_contain_error(&else_kinds)
        {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::IfBranchTypeMismatch)
                    .with_arg(DiagnosticArg::text("form", form.construct()))
                    .with_arg(DiagnosticArg::text(
                        "then",
                        self.result_kinds_name(&then_kinds),
                    ))
                    .with_arg(DiagnosticArg::text(
                        "else",
                        self.result_kinds_name(&else_kinds),
                    )),
            );
        }
        Expr::If {
            condition: Box::new(condition),
            refinement,
            then_branch: Box::new(then_branch),
            else_branch: Box::new(else_branch),
            span,
        }
    }

    /// Lowers `select (target by test) key, key => body; … end` as a
    /// conditional whose arm tests match the target against each key in turn.
    ///
    /// The target is evaluated once, before any key. A local or a literal is
    /// read where it is, so each arm narrows a local as `if (x == key)`
    /// would; anything else is bound to a hidden local first, as is a `by`
    /// test that is not a name. A key matches when `target == key`, or
    /// `test(target, key)` with `by`; integer keys against an integer target
    /// compare inline. Without an `otherwise`, the default body signals a
    /// `<select-error>` holding the target, so the arms keep their values and
    /// a handler or restart can supply one.
    ///
    /// Reading a local target again for each key relies on locals being
    /// immutable until the arms run: only a key could change it.
    #[expect(
        clippy::too_many_arguments,
        reason = "the written parts of a select, threaded as the other conditionals are"
    )]
    pub(super) fn lower_select(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        target: &ast::Expr,
        test: Option<&ast::Expr>,
        arms: &[ast::SelectArm],
        otherwise: Option<&ast::Block>,
        span: Span,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        let scope_start = ctx.scope_start();
        let mut lets = Vec::new();
        // Reading a literal again cannot be observed, nor a local that the
        // test and keys, which run between the reads, do not assign. A
        // shared local may change in any call that runs a closure.
        let shared = ctx.shared_names.clone();
        let reassigned = |name: &str| {
            shared.iter().any(|shared| shared == name)
                || test.is_some_and(|test| test.assigns(name))
                || arms
                    .iter()
                    .any(|arm| arm.keys.iter().any(|key| key.assigns(name)))
        };
        let target_ref = if matches!(target, ast::Expr::Name { name, .. } if !reassigned(name))
            || matches!(
                target,
                ast::Expr::Number { .. }
                    | ast::Expr::Float { .. }
                    | ast::Expr::Number32 { .. }
                    | ast::Expr::Bool { .. }
                    | ast::Expr::Symbol { .. }
                    | ast::Expr::ClassName { .. }
            ) {
            target.clone()
        } else {
            let value = self.lower_expr_expected_results(ctx, target, None);
            self.require_scalar_result(ctx, &value, target.span(), "select target");
            if self.expr_kinds(&value).len() != 1 {
                return Expr::Error { span };
            }
            let name = format!("{SELECT_TARGET_LOCAL}@{}", span.start);
            lets.push(self.bind_hidden_local(ctx, id, &name, value, target.span()));
            ast::Expr::Name {
                id,
                name,
                span: target.span(),
            }
        };
        let read = self.lower_expr(ctx, &target_ref);
        let target_kind = self.expr_kind(&read);
        if target_kind == ValueKind::Error {
            ctx.hide_locals_from(scope_start);
            return Expr::Error { span };
        }
        let callee = match test {
            None => None,
            Some(test) => {
                let value = self.lower_expr_expected_results(ctx, test, None);
                if !self.check_select_test(ctx, test.span(), &value) {
                    ctx.hide_locals_from(scope_start);
                    return Expr::Error { span };
                }
                match test {
                    // An operator's name, `\=`, is no name a call can
                    // write, so its value is bound as any other test's.
                    ast::Expr::Name { name, .. } if !reassigned(name) && syntax::is_name(name) => {
                        Some(name.clone())
                    }
                    test => {
                        let name = format!("{SELECT_TEST_LOCAL}@{}", span.start);
                        lets.push(self.bind_hidden_local(ctx, id, &name, value, test.span()));
                        Some(name)
                    }
                }
            }
        };
        let matcher = SelectMatcher {
            id,
            target: target_ref.clone(),
            callee,
        };
        let no_match;
        let default = match otherwise {
            Some(otherwise) => otherwise,
            None => {
                let end = Span::new(span.end, span.end);
                no_match = ast::Block {
                    id,
                    statements: Vec::new(),
                    result: ast::Expr::Signal {
                        id,
                        condition: Box::new(ast::Expr::MakeObject {
                            id,
                            class: Box::new(ast::Expr::ClassName {
                                id,
                                class_name: ConditionClass::SelectError.name().into(),
                                span: end,
                            }),
                            fields: vec![ast::KeywordArg {
                                id,
                                name: "value".into(),
                                value: target_ref,
                                span: end,
                            }],
                            span: end,
                        }),
                        span: end,
                    },
                    span: end,
                };
                &no_match
            }
        };
        let arms = arms
            .iter()
            .map(|arm| ArmRef {
                test: ArmTest::Keys(&arm.keys),
                body: &arm.body,
                span: arm.span,
            })
            .collect::<Vec<_>>();
        let chain = self.lower_conditional(
            ctx,
            Conditional::Select,
            &arms,
            Some(default),
            span,
            expected_results,
            Some(&matcher),
        );
        ctx.hide_locals_from(scope_start);
        if lets.is_empty() {
            return chain;
        }
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: lets.into_iter().map(Statement::Let).collect(),
                result: chain,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Reports a `select`'s `by` test, lowered to `test`, unless it is a
    /// function of the target and a key that answers a `<boolean>`, as far
    /// as its signature says. Returns whether the arms can call it.
    pub(super) fn check_select_test(
        &self,
        ctx: &mut FunctionContext,
        span: Span,
        test: &Expr,
    ) -> bool {
        let kinds = self.expr_kinds(test);
        if result_kinds_contain_error(&kinds) {
            return false;
        }
        let actual = match kinds.as_slice() {
            [ValueKind::GenericFunctionObject(_)] => return true,
            [kind] if self.is_callable_kind(*kind) => match self.expr_callable_signature(test) {
                Some(signature) if signature.params.len() != 2 || signature.results.is_empty() => {
                    self.callable_signature_name(&signature)
                }
                _ => return true,
            },
            [kind] => self.kind_name(*kind),
            kinds => self.result_kinds_name(kinds),
        };
        ctx.diagnostics.push(
            Diagnostic::error(span, DiagnosticCode::SelectTestTypeMismatch)
                .with_arg(DiagnosticArg::text("actual", actual)),
        );
        false
    }

    /// Binds `value` to the hidden local `name`, which source cannot name.
    pub(super) fn bind_hidden_local(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        name: &str,
        value: Expr,
        span: Span,
    ) -> Let {
        let definition = DefinitionId::new(
            self.source_file,
            DefinitionKind::Local,
            name,
            &id.raw().to_string(),
        );
        let local = ctx.add_local(
            definition,
            name.into(),
            self.expr_kind(&value),
            self.expr_callable_signature(&value),
            span,
        );
        Let {
            local,
            locals: vec![local],
            value,
            span,
        }
    }

    /// Lowers a `select` arm's keys to its test: whether any key matches the
    /// target, tried in order. Each key's own test must be a `<boolean>`.
    pub(super) fn lower_key_tests(
        &mut self,
        ctx: &mut FunctionContext,
        matcher: &SelectMatcher,
        keys: &[ast::Expr],
        span: Span,
    ) -> Expr {
        let mut tests = Vec::with_capacity(keys.len());
        for key in keys {
            let test = match &matcher.callee {
                None => ast::Expr::Identical {
                    id: matcher.id,
                    lhs: Box::new(matcher.target.clone()),
                    rhs: Box::new(key.clone()),
                    span: key.span(),
                },
                Some(callee) => ast::Expr::Call {
                    id: matcher.id,
                    callee: callee.clone(),
                    args: vec![matcher.target.clone(), key.clone()],
                    keywords: Vec::new(),
                    span: key.span(),
                },
            };
            let test = self.lower_expr(ctx, &test);
            tests.push(self.lower_test(test));
        }
        // `k1, k2 => body` runs its body when either key matches.
        let mut tests = tests.into_iter().rev();
        let Some(last) = tests.next() else {
            return Expr::Error { span };
        };
        tests.fold(last, |rest, test| Expr::If {
            span: Span::new(test.span().start, rest.span().end),
            refinement: None,
            then_branch: Box::new(Expr::ConstBool {
                value: true,
                span: test.span(),
            }),
            condition: Box::new(test),
            else_branch: Box::new(rest),
        })
    }

    /// Lowers `test`, a scalar expression ([`Self::lower_expr`]), to the
    /// `<boolean>` a branch takes. As in Dylan, any value is a test, true
    /// unless it is `#f`: a `<boolean>` test is itself, an `<object>` one
    /// is `test ~== #f`, and one of a type that excludes `#f` (an
    /// `<integer>`, a class other than `<object>`) runs for its effects and
    /// is true. One producing no value was reported when it was lowered.
    pub(super) fn lower_test(&self, test: Expr) -> Expr {
        let span = test.span();
        match self.expr_kinds(&test).as_slice() {
            [ValueKind::Bool] => test,
            kinds if result_kinds_contain_error(kinds) => test,
            [ValueKind::Any | ValueKind::Union(_)] => Expr::If {
                condition: Box::new(Expr::Identical {
                    lhs: Box::new(test),
                    rhs: Box::new(Expr::ConstBool { value: false, span }),
                    span,
                }),
                refinement: None,
                then_branch: Box::new(Expr::ConstBool { value: false, span }),
                else_branch: Box::new(Expr::ConstBool { value: true, span }),
                span,
            },
            [_] => Expr::Block {
                exit: None,
                body: Box::new(Block {
                    statements: vec![Statement::Expr(test)],
                    result: Expr::ConstBool { value: true, span },
                    span,
                }),
                cleanup: None,
                span,
            },
            _ => Expr::Error { span },
        }
    }

    /// Lowers `lhs | rhs`: `lhs`'s value when it is true, otherwise
    /// `rhs`'s, evaluated only then.
    ///
    /// A `<boolean>` `lhs` is `if (lhs) #t else rhs end`, so `rhs` sees
    /// what `lhs` being false established, as `|` always has. Any other
    /// value is answered when true: a name is read again, which is pure,
    /// so a local's narrowing reaches both arms; anything else is bound to
    /// a hidden local first, so it is evaluated once.
    pub(super) fn lower_or(
        &mut self,
        ctx: &mut FunctionContext,
        id: AstNodeId,
        lhs: &ast::Expr,
        rhs: &ast::Expr,
        span: Span,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        let block = |result: ast::Expr| ast::Block {
            id,
            statements: Vec::new(),
            span: result.span(),
            result,
        };
        let otherwise = block(rhs.clone());
        let arm = |test, body| ArmRef {
            test,
            body,
            span: lhs.span(),
        };
        let test = self.lower_expr(ctx, lhs);
        if matches!(self.expr_kinds(&test).as_slice(), [ValueKind::Bool]) {
            let body = block(ast::Expr::Bool {
                id,
                value: true,
                span: lhs.span(),
            });
            return self.lower_conditional(
                ctx,
                Conditional::If,
                &[arm(ArmTest::Lowered(&test), &body)],
                Some(&otherwise),
                span,
                expected_results,
                None,
            );
        }
        if matches!(lhs, ast::Expr::Name { .. }) {
            let body = block(lhs.clone());
            return self.lower_conditional(
                ctx,
                Conditional::If,
                &[arm(ArmTest::Lowered(&test), &body)],
                Some(&otherwise),
                span,
                expected_results,
                None,
            );
        }
        let scope_start = ctx.scope_start();
        let name = format!("{OR_VALUE_LOCAL}@{}", span.start);
        let binding = self.bind_hidden_local(ctx, id, &name, test, lhs.span());
        let read = ast::Expr::Name {
            id,
            name,
            span: lhs.span(),
        };
        let body = block(read.clone());
        let chain = self.lower_conditional(
            ctx,
            Conditional::If,
            &[arm(ArmTest::Expr(&read), &body)],
            Some(&otherwise),
            span,
            expected_results,
            None,
        );
        ctx.hide_locals_from(scope_start);
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(binding)],
                result: chain,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Lowers a conditional arm's body in its own scope: its `let`s end with
    /// it. A body without `let`s is just its result expression.
    pub(super) fn lower_body_expr(
        &mut self,
        ctx: &mut FunctionContext,
        body: &ast::Block,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        let scope_start = ctx.scope_start();
        let block = self.lower_block(ctx, body, expected_results);
        ctx.hide_locals_from(scope_start);
        if block.statements.is_empty() {
            return block.result;
        }
        Expr::Block {
            exit: None,
            span: block.span,
            body: Box::new(block),
            cleanup: None,
        }
    }

    pub(super) fn adopt_divergent_kinds(&self, expr: &mut Expr, sibling: &Expr) {
        if matches!(sibling, Expr::Signal { .. }) {
            return;
        }
        let kinds = self.expr_kinds(sibling);
        if result_kinds_contain_error(&kinds) {
            return;
        }
        let sigs = self.expr_result_callable_signatures(sibling);
        let mut expr = expr;
        // A body with `let`s ends in the expression that may diverge.
        while let Expr::Block {
            exit: None,
            cleanup: None,
            body,
            ..
        } = expr
        {
            expr = &mut body.result;
        }
        if let Expr::Signal {
            result_kinds,
            result_callable_sigs,
            ..
        } = expr
        {
            *result_kinds = kinds;
            *result_callable_sigs = sigs;
        }
    }

    pub(super) fn lower_handle(
        &mut self,
        ctx: &mut FunctionContext,
        body: &ast::Expr,
        restart: &ast::Restart,
        span: Span,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        let specializer = self
            .resolve_class(&restart.class_name)
            .map(|class| class.id)
            .unwrap_or_else(|| {
                // Lowering to the AST reported a restart it found no class for.
                if !restart.class_name.is_empty() {
                    ctx.diagnostics.push(
                        Diagnostic::error(restart.span, DiagnosticCode::UnresolvedClass)
                            .with_arg(DiagnosticArg::text("class", restart.class_name.clone())),
                    );
                }
                ClassId(u32::MAX)
            });

        let guard = restart
            .guard
            .as_ref()
            .map(|guard| Box::new(self.lower_restart_guard(ctx, restart, guard)));
        let scope_start = ctx.scope_start();
        let condition_local = restart.condition_name.as_ref().map(|name| {
            if ctx.find_local(name).is_some() {
                ctx.diagnostics.push(
                    Diagnostic::error(restart.condition_span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("local", name.clone())),
                );
            }
            ctx.add_local(
                self.restart_condition_definition(restart, name),
                name.clone(),
                ValueKind::Object(specializer),
                None,
                restart.condition_span,
            )
        });
        // Where fewer values are expected than an arm has, it keeps the
        // first, as a single-value position does.
        let expected_count = expected_results.map_or(0, <[ValueKind]>::len);
        // Where no values are expected, each arm runs for its effects: it is
        // lowered as a statement would be and its values are discarded, so
        // the arms need not agree.
        let discarded = expected_results.is_some_and(<[ValueKind]>::is_empty);
        let restart_expected = if discarded { None } else { expected_results };
        let restart_body = self.lower_expr_expected_results(ctx, &restart.body, restart_expected);
        let restart_body = self.take_values(ctx, restart_body, expected_count);
        // A `signal` in the body takes the restart's own values, whether or
        // not the handle discards them.
        let signal_kinds = self.expr_kinds(&restart_body);
        let signal_callable_sigs = self.expr_result_callable_signatures(&restart_body);
        let restart_body = if discarded {
            discard_values(self, restart_body)
        } else {
            restart_body
        };
        let restart_kinds = self.expr_kinds(&restart_body);
        let restart_callable_sigs = self.expr_result_callable_signatures(&restart_body);
        ctx.hide_locals_from(scope_start);

        ctx.push_restart(ActiveRestart {
            specializer,
            result_kinds: signal_kinds,
            result_callable_sigs: signal_callable_sigs,
        });
        let mut body = if discarded {
            let body = self.lower_expr_expected_results(ctx, body, effect_expectation(body));
            discard_values(self, body)
        } else {
            let body = self.lower_expr_expected_results(ctx, body, expected_results);
            self.take_values(ctx, body, expected_count)
        };
        ctx.pop_restart();
        self.adopt_divergent_kinds(&mut body, &restart_body);

        let body_kinds = self.expr_kinds(&body);
        let joined = self.join_arm_kinds(&body_kinds, &restart_kinds);
        // Both sides already fixed the restart's result kinds, so integer
        // types must agree exactly here; nothing widens one to the other.
        if (joined.is_none() || integer_types_differ(&body_kinds, &restart_kinds))
            && !result_kinds_contain_error(&body_kinds)
            && !result_kinds_contain_error(&restart_kinds)
        {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::HandleRestartResultMismatch)
                    .with_arg(DiagnosticArg::text(
                        "body",
                        self.result_kinds_name(&body_kinds),
                    ))
                    .with_arg(DiagnosticArg::text(
                        "restart",
                        self.result_kinds_name(&restart_kinds),
                    )),
            );
        }

        // The handle produces whichever arm runs, so its results are the
        // join; the handler's callable signatures describe them only while
        // the join is the handler's own kinds.
        let result_kinds = joined.unwrap_or_else(|| restart_kinds.clone());
        let result_callable_sigs = if result_kinds == restart_kinds {
            restart_callable_sigs
        } else {
            vec![None; result_kinds.len()]
        };
        Expr::Handle {
            body: Box::new(body),
            restart: Restart {
                specializer,
                condition_local,
                guard,
                body: Box::new(restart_body),
                result_kinds,
                result_callable_sigs,
                span: restart.span,
            },
            span,
        }
    }

    /// Lowers a `block` expression. Locals of the body and of the cleanup
    /// are scoped to their own bodies; the exit procedure is visible in the
    /// body only, because its binding has ended before the cleanup runs.
    ///
    /// The exit's parameter kinds are the block's result kinds. They come
    /// from the context, else the provisional open-result kinds, so a block
    /// producing other values needs a typed context, such as an annotated
    /// `let`.
    pub(super) fn lower_block_expr(
        &mut self,
        ctx: &mut FunctionContext,
        exit: Option<&ast::BlockExit>,
        body: &ast::Block,
        cleanup: Option<&ast::Block>,
        span: Span,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        let scope_start = ctx.scope_start();
        let exit = exit.map(|exit| {
            // As in Dylan, an exit takes any object where nothing narrower
            // is expected, so it joins the body's values as an arm would.
            let result_kinds =
                expected_results.map_or_else(|| vec![ValueKind::Any], <[ValueKind]>::to_vec);
            if ctx.find_local(&exit.name).is_some() {
                ctx.diagnostics.push(
                    Diagnostic::error(exit.span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("local", exit.name.clone())),
                );
            }
            let definition = DefinitionId::new(
                self.source_file,
                DefinitionKind::Local,
                &exit.name,
                &exit.id.raw().to_string(),
            );
            ctx.exit_definitions.push(definition);
            let local = ctx.add_local(
                definition,
                exit.name.clone(),
                ValueKind::Callable,
                Some(CallableSignature::flat(
                    result_kinds.clone(),
                    result_kinds.clone(),
                )),
                exit.span,
            );
            BlockExit {
                local,
                result_kinds,
            }
        });
        let body_expected = exit
            .as_ref()
            .map_or(expected_results, |exit| Some(exit.result_kinds.as_slice()));
        let mut body = self.lower_block(ctx, body, body_expected);
        ctx.hide_locals_from(scope_start);
        if let Some(exit) = &exit {
            // A limited integer body widens to an `<integer>` exit.
            if let ([ValueKind::I64], [narrow @ (ValueKind::I32 | ValueKind::U32)]) = (
                exit.result_kinds.as_slice(),
                self.expr_kinds(&body.result).as_slice(),
            ) && let Some(from) = NumericKind::of(*narrow)
            {
                let result = core::mem::replace(&mut body.result, Expr::Error { span });
                body.result = promote_operand(result, from, NumericKind::Integer);
            }
            // The block produces the body's values or the exit's, so the two
            // must join; the block's result kinds are that join.
            let body_kinds = self.expr_kinds(&body.result);
            if self
                .join_arm_kinds(&body_kinds, &exit.result_kinds)
                .is_none()
                && !result_kinds_contain_error(&body_kinds)
            {
                ctx.diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::BlockExitResultMismatch)
                        .with_arg(DiagnosticArg::text(
                            "body",
                            self.result_kinds_name(&body_kinds),
                        ))
                        .with_arg(DiagnosticArg::text(
                            "exit",
                            self.result_kinds_name(&exit.result_kinds),
                        )),
                );
            }
        }
        let cleanup = cleanup.map(|cleanup| {
            let scope_start = ctx.scope_start();
            // A cleanup runs for its effects, as a statement does.
            let cleanup = self.lower_block(ctx, cleanup, effect_expectation(&cleanup.result));
            ctx.hide_locals_from(scope_start);
            Box::new(cleanup)
        });
        Expr::Block {
            exit,
            body: Box::new(body),
            cleanup,
            span,
        }
    }

    /// Lowers a restart guard to a closure over the handle's locals taking
    /// the condition, typed by the clause's class, and returning `<boolean>`.
    pub(super) fn lower_restart_guard(
        &mut self,
        ctx: &mut FunctionContext,
        restart: &ast::Restart,
        guard: &ast::Expr,
    ) -> Expr {
        let span = guard.span();
        let param = ast::FunctionParam {
            id: restart.id,
            name: restart
                .condition_name
                .clone()
                .unwrap_or_else(|| "$condition".into()),
            type_annotation: Some(ast::TypeExpr::Named {
                name: restart.class_name.clone(),
                span: restart.condition_span,
            }),
            span: restart.condition_span,
        };
        let body = ast::Block {
            id: guard.id(),
            statements: Vec::new(),
            result: guard.clone(),
            span,
        };
        let closure = self.lower_closure_expr(
            ctx,
            core::slice::from_ref(&param),
            None,
            None,
            &body,
            span,
            None,
        );
        if let Expr::Closure { closure, .. } = &closure
            && let Some(closure) = self.closures.get_mut(closure.0 as usize)
        {
            closure.restart_guard = true;
        }
        let results = match &closure {
            Expr::Closure {
                callable_signature, ..
            } => callable_signature.results.clone(),
            _ => Vec::new(),
        };
        if !matches!(results.as_slice(), [ValueKind::Bool] | [ValueKind::Error]) {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::RestartGuardTypeMismatch).with_arg(
                    DiagnosticArg::text("actual", self.result_kinds_name(&results)),
                ),
            );
        }
        closure
    }

    /// Lowers the operands of a numeric operator.
    ///
    /// The left operand keeps the legacy integer result hint used by
    /// open-result forms such as `apply` and `signal`; the right operand is
    /// hinted with the left operand's numeric kind, so `x * apply(f, v)`
    /// with a float `x` expects a float result.
    pub(super) fn lower_numeric_operands(
        &mut self,
        ctx: &mut FunctionContext,
        lhs: &ast::Expr,
        rhs: &ast::Expr,
    ) -> (Expr, Expr) {
        let lhs = self.lower_expr_expected(ctx, lhs, Some(ValueKind::I64));
        let hint =
            NumericKind::of(self.expr_kind(&lhs)).map_or(ValueKind::I64, NumericKind::value_kind);
        let rhs = self.lower_expr_expected(ctx, rhs, Some(hint));
        // A literal on the left adopts a 32-bit right operand's type, as one
        // on the right already did through the hint: `1 + x` like `x + 1`.
        let lhs = adapt_literal(lhs, Some(&[self.expr_kind(&rhs)]));
        (lhs, rhs)
    }

    /// Returns the numeric kinds of two operands.
    ///
    /// Reports `code` and returns `None` when either is not a number; callers
    /// then produce an error expression so the mismatch is reported once
    /// rather than cascading into result-type diagnostics. An erroneous
    /// operand takes the other operand's kind.
    pub(super) fn numeric_operand_kinds(
        &self,
        ctx: &mut FunctionContext,
        span: Span,
        lhs: &Expr,
        rhs: &Expr,
        code: DiagnosticCode,
    ) -> Option<(NumericKind, NumericKind)> {
        let lhs_kind = self.expr_kind(lhs);
        let rhs_kind = self.expr_kind(rhs);
        match (NumericKind::of(lhs_kind), NumericKind::of(rhs_kind)) {
            (Some(lhs), Some(rhs)) => return Some((lhs, rhs)),
            (Some(kind), None) if rhs_kind == ValueKind::Error => return Some((kind, kind)),
            (None, Some(kind)) if lhs_kind == ValueKind::Error => return Some((kind, kind)),
            (None, None) if lhs_kind == ValueKind::Error && rhs_kind == ValueKind::Error => {
                return Some((NumericKind::Integer, NumericKind::Integer));
            }
            _ => {}
        }
        ctx.diagnostics.push(
            Diagnostic::error(span, code)
                .with_arg(DiagnosticArg::text("lhs", self.kind_name(lhs_kind)))
                .with_arg(DiagnosticArg::text("rhs", self.kind_name(rhs_kind))),
        );
        None
    }

    /// Lowers a call of `logand`, `logior`, `logxor`, `shift-left` or
    /// `shift-right`. Their operands must be statically known integers;
    /// the rules come from [`promotion::arithmetic`]. A constant shift
    /// count is checked here; any other is checked when it runs.
    pub(super) fn lower_bitwise(
        &mut self,
        ctx: &mut FunctionContext,
        op: BinaryOp,
        args: Vec<Expr>,
        span: Span,
    ) -> Expr {
        let [lhs, rhs] = match <[Expr; 2]>::try_from(args) {
            Ok(args) => args,
            Err(args) => {
                ctx.diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::FunctionArityMismatch)
                        .with_arg(DiagnosticArg::text("callee", op.symbol()))
                        .with_arg(DiagnosticArg::unsigned("expected_count", 2))
                        .with_arg(DiagnosticArg::unsigned(
                            "actual_count",
                            u64::try_from(args.len()).unwrap_or(u64::MAX),
                        )),
                );
                return Expr::Error { span };
            }
        };
        // Literals adopt a 32-bit partner's type, as for arithmetic.
        let rhs = adapt_literal(rhs, Some(&[self.expr_kind(&lhs)]));
        let lhs = adapt_literal(lhs, Some(&[self.expr_kind(&rhs)]));
        let (lhs_kind, rhs_kind) = (self.expr_kind(&lhs), self.expr_kind(&rhs));
        if lhs_kind == ValueKind::Error || rhs_kind == ValueKind::Error {
            return Expr::Error { span };
        }
        let rule = match (NumericKind::of(lhs_kind), NumericKind::of(rhs_kind)) {
            (Some(lhs_numeric), Some(rhs_numeric)) => {
                match promotion::arithmetic(op, lhs_numeric, rhs_numeric) {
                    promotion::ArithmeticRule::Promote { kind } => {
                        Some((kind, lhs_numeric, rhs_numeric))
                    }
                    promotion::ArithmeticRule::Undefined => None,
                }
            }
            _ => None,
        };
        let Some((kind, lhs_numeric, rhs_numeric)) = rule else {
            ctx.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::IntegerOperandTypeMismatch)
                    .with_arg(DiagnosticArg::text("function", op.symbol()))
                    .with_arg(DiagnosticArg::text("lhs", self.kind_name(lhs_kind)))
                    .with_arg(DiagnosticArg::text("rhs", self.kind_name(rhs_kind))),
            );
            return Expr::Error { span };
        };
        if op.is_shift() {
            let count = match &rhs {
                Expr::ConstI64 { value, .. } => Some(*value),
                Expr::Const32 {
                    value: Number32::I32(value),
                    ..
                } => Some(i64::from(*value)),
                Expr::Const32 {
                    value: Number32::U32(value),
                    ..
                } => Some(i64::from(*value)),
                _ => None,
            };
            if let Some(count) = count
                && !(0..32).contains(&count)
            {
                ctx.diagnostics.push(
                    Diagnostic::error(rhs.span(), DiagnosticCode::ShiftCountOutOfRange)
                        .with_arg(DiagnosticArg::text("function", op.symbol()))
                        .with_arg(DiagnosticArg::text("count", format!("{count}"))),
                );
                return Expr::Error { span };
            }
        }
        Expr::Binary {
            site: None,
            op,
            kind,
            lhs: Box::new(promote_operand(lhs, lhs_numeric, kind)),
            rhs: Box::new(promote_operand(rhs, rhs_numeric, kind)),
            span,
        }
    }

    /// Lowers `+%`, `-%` or `*%`. Wrapping needs a modulus, so both
    /// operands must already share one fixed-width type; there is no
    /// promotion and no dispatch.
    pub(super) fn lower_wrapping(
        &mut self,
        ctx: &mut FunctionContext,
        op: BinaryOp,
        lhs: Expr,
        rhs: Expr,
        span: Span,
    ) -> Expr {
        let (lhs_kind, rhs_kind) = (self.expr_kind(&lhs), self.expr_kind(&rhs));
        if lhs_kind == ValueKind::Error || rhs_kind == ValueKind::Error {
            return Expr::Error { span };
        }
        match (NumericKind::of(lhs_kind), NumericKind::of(rhs_kind)) {
            (Some(lhs_kind), Some(rhs_kind))
                if matches!(
                    promotion::arithmetic(op, lhs_kind, rhs_kind),
                    promotion::ArithmeticRule::Promote { .. }
                ) =>
            {
                Expr::Binary {
                    site: None,
                    op,
                    kind: lhs_kind,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    span,
                }
            }
            _ => {
                ctx.diagnostics.push(
                    Diagnostic::error(span, DiagnosticCode::WrappingOperandTypeMismatch)
                        .with_arg(DiagnosticArg::text("op", op.symbol()))
                        .with_arg(DiagnosticArg::text("lhs", self.kind_name(lhs_kind)))
                        .with_arg(DiagnosticArg::text("rhs", self.kind_name(rhs_kind))),
                );
                Expr::Error { span }
            }
        }
    }

    pub(super) fn lower_compare(
        &mut self,
        ctx: &mut FunctionContext,
        op: ast::CompareOp,
        lhs: Expr,
        rhs: Expr,
        span: Span,
    ) -> Expr {
        // `=` lowers its operands without a numeric hint, so a literal
        // adopts a 32-bit partner's type here, as it does for `<`.
        let rhs = adapt_literal(rhs, Some(&[self.expr_kind(&lhs)]));
        let lhs = adapt_literal(lhs, Some(&[self.expr_kind(&rhs)]));
        let lhs_kind = self.expr_kind(&lhs);
        let rhs_kind = self.expr_kind(&rhs);
        // Type objects compare as types: the same class, the same range of
        // integers whatever its name, or the same subclass bound.
        let type_object = |kind| kind != ValueKind::Any && self.is_type_object_kind(kind);
        if op == ast::CompareOp::Eq && type_object(lhs_kind) && type_object(rhs_kind) {
            return Expr::ValueEqual {
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                kind: lhs_kind,
                span,
            };
        }
        // Positions compare by byte offset, which orders the places in one
        // string.
        if lhs_kind == ValueKind::Position && rhs_kind == ValueKind::Position {
            return Expr::IntrinsicCall {
                intrinsic: Intrinsic::PositionCompare(op.into()),
                args: vec![lhs, rhs],
                result_kind: ValueKind::Bool,
                span,
            };
        }
        // Strings order by scalar value, as UTF-8 byte order gives: the
        // host answers -1, 0 or 1, compared with 0. `=` compares contents
        // below.
        if op != ast::CompareOp::Eq
            && lhs_kind == rhs_kind
            && matches!(lhs_kind, ValueKind::String(_))
        {
            let order = Expr::IntrinsicCall {
                intrinsic: Intrinsic::Text(TextFunction::StringOrder),
                args: vec![lhs, rhs],
                result_kind: ValueKind::I64,
                span,
            };
            let zero = Expr::ConstI64 { value: 0, span };
            return compare_numbers(
                op.into(),
                (order, NumericKind::Integer),
                (zero, NumericKind::Integer),
                span,
            );
        }
        // Characters compare by scalar value, which orders them as UTF-8
        // orders their encodings.
        if lhs_kind == ValueKind::Char && rhs_kind == ValueKind::Char {
            return Expr::IntrinsicCall {
                intrinsic: Intrinsic::CharCompare(op.into()),
                args: vec![lhs, rhs],
                result_kind: ValueKind::Bool,
                span,
            };
        }
        if Self::dispatches_numerically(&[lhs_kind, rhs_kind]) {
            return self.numeric_dispatch(
                promotion::NumericOperator::Compare(op.into()),
                vec![lhs, rhs],
                span,
            );
        }
        let numeric = |kind: ValueKind| NumericKind::of(kind).is_some() || kind == ValueKind::Error;
        if op != ast::CompareOp::Eq || (numeric(lhs_kind) && numeric(rhs_kind)) {
            let Some((lhs_kind, rhs_kind)) = self.numeric_operand_kinds(
                ctx,
                span,
                &lhs,
                &rhs,
                DiagnosticCode::ComparisonOperandTypeMismatch,
            ) else {
                return Expr::Error { span };
            };
            return compare_numbers(op.into(), (lhs, lhs_kind), (rhs, rhs_kind), span);
        }

        if lhs_kind == rhs_kind && matches!(lhs_kind, ValueKind::String(_) | ValueKind::Symbol(_)) {
            return Expr::ValueEqual {
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                kind: lhs_kind,
                span,
            };
        }
        // `=` is defined on any two objects, as in Dylan: an `<object>`
        // operand sends to its generic, whose default method is `==`.
        if lhs_kind == ValueKind::Any || rhs_kind == ValueKind::Any {
            return self.numeric_dispatch(
                promotion::NumericOperator::Compare(op.into()),
                vec![lhs, rhs],
                span,
            );
        }

        ctx.diagnostics.push(
            Diagnostic::error(span, DiagnosticCode::ComparisonOperandTypeMismatch)
                .with_arg(DiagnosticArg::text("lhs", self.kind_name(lhs_kind)))
                .with_arg(DiagnosticArg::text("rhs", self.kind_name(rhs_kind))),
        );
        Expr::Error { span }
    }

    /// Lowers `lhs == rhs`, Dylan's identity test: it never dispatches and
    /// is defined on every pair of objects.
    ///
    /// Heap objects are identical when they are the same object. Numbers and
    /// booleans have no identity apart from their value, so they are
    /// identical when they are the same class and the same value: integers
    /// by value, whatever `<integer>` or limited representation holds them,
    /// and floats by class and bit pattern. Boxing never changes the answer.
    pub(super) fn lower_identical(
        &mut self,
        ctx: &mut FunctionContext,
        lhs: Expr,
        rhs: Expr,
        span: Span,
    ) -> Expr {
        let lhs_kind = self.expr_kind(&lhs);
        let rhs_kind = self.expr_kind(&rhs);
        // Exact integers are identical exactly when they are equal, so two
        // unboxed integers compare as `=` compares them, without boxing.
        let integer = |kind| matches!(kind, ValueKind::I64 | ValueKind::I32 | ValueKind::U32);
        if integer(lhs_kind) && integer(rhs_kind) {
            return self.lower_compare(ctx, ast::CompareOp::Eq, lhs, rhs, span);
        }
        // So are characters, by scalar value, and positions, by offset.
        if (lhs_kind == ValueKind::Char && rhs_kind == ValueKind::Char)
            || (lhs_kind == ValueKind::Position && rhs_kind == ValueKind::Position)
        {
            return self.lower_compare(ctx, ast::CompareOp::Eq, lhs, rhs, span);
        }
        // Every value is an object, so only an operand that failed to
        // check stops the test.
        if lhs_kind == ValueKind::Error || rhs_kind == ValueKind::Error {
            return Expr::Error { span };
        }
        Expr::Identical {
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            span,
        }
    }

    /// Lowers `name := value` for a `let` local `name`.
    ///
    /// The value must have the local's declared category, which for a
    /// local declared without a type is its initializer's, and passes the
    /// local's range check when the local is limited.
    pub(super) fn lower_local_assign(
        &mut self,
        ctx: &mut FunctionContext,
        name: &str,
        name_span: Span,
        value: &ast::Expr,
        span: Span,
    ) -> Expr {
        let Some(local) = ctx.find_local(name) else {
            if let Some(capture) = ctx.find_capture_or_add(name) {
                return self.lower_capture_assign(ctx, capture, name, name_span, value, span);
            }
            let _ = self.lower_expr(ctx, value);
            let kind = if self.resolve_constant(name).is_some() {
                "constant"
            } else if self.resolve_function(name).is_some() || self.resolve_generic(name).is_some()
            {
                "function"
            } else {
                ctx.diagnostics.push(
                    Diagnostic::error(name_span, DiagnosticCode::UnresolvedLocal)
                        .with_arg(DiagnosticArg::text("local", name)),
                );
                return Expr::Error { span };
            };
            ctx.diagnostics.push(
                Diagnostic::error(name_span, DiagnosticCode::AssignmentTargetNotAssignable)
                    .with_arg(DiagnosticArg::text("name", name))
                    .with_arg(DiagnosticArg::text("kind", kind)),
            );
            return Expr::Error { span };
        };
        if !ctx.assignable.contains(&local) {
            let _ = self.lower_expr(ctx, value);
            let definition = ctx
                .locals
                .get(local.0 as usize)
                .map(|local| local.definition);
            let exit =
                definition.is_some_and(|definition| ctx.exit_definitions.contains(&definition));
            let loop_variable =
                definition.is_some_and(|definition| ctx.loop_variables.contains(&definition));
            let kind = if loop_variable {
                "`for` loop variable"
            } else if exit {
                "block exit procedure"
            } else {
                "restart's condition"
            };
            ctx.diagnostics.push(
                Diagnostic::error(name_span, DiagnosticCode::AssignmentTargetNotAssignable)
                    .with_arg(DiagnosticArg::text("name", name))
                    .with_arg(DiagnosticArg::text("kind", kind)),
            );
            return Expr::Error { span };
        }
        let kind = ctx.local_kind(local);
        let signature = ctx.local_callable_signature(local);
        let binding = ctx.locals.get(local.0 as usize);
        let range = binding.and_then(|local| local.range);
        let untyped = binding.map(|binding| binding.span).filter(|span| {
            self.tracks_untyped_let(*span) && self.untyped_lets.contains(&(span.start, span.end))
        });
        let value = match untyped {
            Some(binding) => self.lower_untyped_assigned_value(
                ctx,
                name,
                binding,
                kind,
                signature.as_ref(),
                value,
            ),
            None => self.lower_assigned_value(ctx, name, kind, signature.as_ref(), range, value),
        };
        ctx.note_assignment(local);
        Expr::AssignLocal {
            local,
            result_kind: kind,
            callable_signature: signature,
            value: Box::new(value),
            span,
        }
    }

    /// Lowers `name := value` inside a closure, where `name` is the
    /// capture `capture` of an enclosing local. Only a shared local, which
    /// lives in a cell the closure holds, can be assigned this way: a `let`
    /// local is shared whenever a closure assigns it.
    pub(super) fn lower_capture_assign(
        &mut self,
        ctx: &mut FunctionContext,
        capture: CaptureId,
        name: &str,
        name_span: Span,
        value: &ast::Expr,
        span: Span,
    ) -> Expr {
        let Some(captured) = ctx.captures.get(capture.0 as usize).cloned() else {
            return Expr::Error { span };
        };
        if !captured.shared {
            let _ = self.lower_expr(ctx, value);
            let source = ctx
                .capture_sources
                .iter()
                .find(|source| source.id == captured.source)
                .map(|source| source.definition);
            let exit = source.is_some_and(|source| ctx.exit_definitions.contains(&source));
            let loop_variable = source.is_some_and(|source| ctx.loop_variables.contains(&source));
            let kind = if exit {
                "block exit procedure"
            } else if loop_variable {
                "`for` loop variable"
            } else {
                "restart's condition"
            };
            ctx.diagnostics.push(
                Diagnostic::error(name_span, DiagnosticCode::AssignmentTargetNotAssignable)
                    .with_arg(DiagnosticArg::text("name", name))
                    .with_arg(DiagnosticArg::text("kind", kind)),
            );
            return Expr::Error { span };
        }
        // A capture carries its source binding's span.
        let untyped = Some(captured.span).filter(|span| {
            self.tracks_untyped_let(*span) && self.untyped_lets.contains(&(span.start, span.end))
        });
        let value = match untyped {
            Some(binding) => self.lower_untyped_assigned_value(
                ctx,
                name,
                binding,
                captured.kind,
                captured.callable_signature.as_ref(),
                value,
            ),
            None => self.lower_assigned_value(
                ctx,
                name,
                captured.kind,
                captured.callable_signature.as_ref(),
                captured.range,
                value,
            ),
        };
        if !ctx.assigned_captures.contains(&captured.source) {
            ctx.assigned_captures.push(captured.source);
        }
        Expr::AssignCapture {
            capture,
            result_kind: captured.kind,
            callable_signature: captured.callable_signature,
            value: Box::new(value),
            span,
        }
    }

    /// Lowers the value `:=` stores in the local `name` declared `kind`,
    /// checked against its callable `signature` and limited `range`.
    pub(super) fn lower_assigned_value(
        &mut self,
        ctx: &mut FunctionContext,
        name: &str,
        kind: ValueKind,
        signature: Option<&CallableSignature>,
        range: Option<IntRange>,
        value: &ast::Expr,
    ) -> Expr {
        let value_expr = self
            .lower_method_against(ctx, value, signature)
            .unwrap_or_else(|| {
                self.lower_expr_expected_results(ctx, value, Some(core::slice::from_ref(&kind)))
            });
        let value_expr = self.take_values(ctx, value_expr, 1);
        let actual_kinds = self.expr_kinds(&value_expr);
        let actual_kind = self.expr_kind(&value_expr);
        let mismatch = |expected: String, actual: String| {
            Diagnostic::error(value.span(), DiagnosticCode::LocalAssignmentTypeMismatch)
                .with_arg(DiagnosticArg::text("local", name))
                .with_arg(DiagnosticArg::text("expected", expected))
                .with_arg(DiagnosticArg::text("actual", actual))
        };
        let mut value_expr = value_expr;
        if actual_kinds.len() != 1 && !result_kinds_contain_error(&actual_kinds) {
            ctx.diagnostics.push(mismatch(
                "1 value".into(),
                self.result_kinds_name(&actual_kinds),
            ));
        } else if !self.kinds_match(kind, actual_kind) {
            value_expr = self.narrow(value_expr, kind, signature);
            if !self.kinds_match(kind, self.expr_kind(&value_expr)) {
                ctx.diagnostics
                    .push(mismatch(self.kind_name(kind), self.kind_name(actual_kind)));
            }
        } else if let Some(expected) = signature {
            let actual = self.expr_callable_signature(&value_expr);
            if !self.callable_signatures_match(Some(expected), actual.as_ref()) {
                let diagnostic = self
                    .callable_variance_diagnostic(value.span(), expected, actual.as_ref())
                    .unwrap_or_else(|| {
                        mismatch(
                            self.callable_signature_name(expected),
                            actual.as_ref().map_or_else(
                                || self.kind_name(actual_kind),
                                |signature| self.callable_signature_name(signature),
                            ),
                        )
                    });
                ctx.diagnostics.push(diagnostic);
            }
        }
        self.limit_value(value_expr, kind, range)
    }

    /// Lowers `while (test) body end` or `until (test) body end`. The body's
    /// locals are scoped to it, and its values are discarded.
    pub(super) fn lower_loop(
        &mut self,
        ctx: &mut FunctionContext,
        kind: ast::LoopKind,
        test: &ast::Expr,
        body: &ast::Block,
        span: Span,
    ) -> Expr {
        let test = self.lower_expr(ctx, test);
        let test = self.lower_test(test);
        let scope = ctx.scope_start();
        // The loop discards its body's values, so a conditional ending the
        // body is lowered as a statement is: its arms need not agree.
        let body = self.lower_block(ctx, body, effect_expectation(&body.result));
        ctx.hide_locals_from(scope);
        Expr::Loop {
            kind: kind.into(),
            test: Box::new(test),
            body: Box::new(body),
            span,
        }
    }

    /// Lowers a `for` loop to a `while` loop over state only the loop can
    /// name, one clause at a time ([`ForPlan`]): the loop runs while every
    /// clause has another value, testing them in order, and steps each
    /// after the body.
    ///
    /// Each clause's expressions are evaluated once, before the loop, in
    /// clause order. Each iteration binds every variable afresh, as `let
    /// name = value;` at the top of the body would, except that `:=` may
    /// not assign it, so a closure may always capture it, capturing that
    /// iteration's value. The loop produces no values.
    pub(super) fn lower_for(
        &mut self,
        ctx: &mut FunctionContext,
        clauses: &[ast::ForClause],
        body: &ast::Block,
        span: Span,
    ) -> Expr {
        let scope = ctx.scope_start();
        let mut statements = Vec::new();
        let plans = clauses
            .iter()
            .map(|clause| match clause {
                ast::ForClause::Numeric(clause) => {
                    self.plan_numeric_for(ctx, clause, &mut statements)
                }
                ast::ForClause::Collection(clause) => {
                    self.plan_collection_for(ctx, clause, &mut statements)
                }
            })
            .collect::<Vec<_>>();
        // Every clause has to have a value for the body to run; the first
        // that has none ends the loop.
        let test = plans
            .iter()
            .rev()
            .map(|plan| plan.test.clone())
            .reduce(|rest, test| Expr::If {
                span: test.span(),
                condition: Box::new(test),
                refinement: None,
                then_branch: Box::new(rest),
                else_branch: Box::new(Expr::ConstBool { value: false, span }),
            })
            .unwrap_or(Expr::ConstBool { value: true, span });
        // The body is lowered as if it began with a `let` per variable, so a
        // variable's annotation and range check are a `let`'s; only its
        // assignability differs.
        let body_scope = ctx.scope_start();
        // Every local of one name shares a definition, so a variable is a
        // loop variable only while its body is lowered: a later `let` of
        // the same name is assignable.
        let loop_variables = ctx.loop_variables.len();
        let mut each = Vec::new();
        let mut bindings = Vec::new();
        for (clause, plan) in clauses.iter().zip(&plans) {
            let mut binding = clause.binding().clone();
            // An element is an `<object>`, which `as` checks against a class
            // or limited type; there is no `as` to a callable type.
            if plan.checked
                && let Some(annotation @ ast::TypeExpr::Callable { .. }) = &binding.type_annotation
            {
                ctx.diagnostics.push(
                    Diagnostic::error(annotation.span(), DiagnosticCode::ForClauseTypeMismatch)
                        .with_arg(DiagnosticArg::text("word", "in"))
                        .with_arg(DiagnosticArg::text(
                            "expected",
                            "a class or limited type for its elements",
                        ))
                        .with_arg(DiagnosticArg::text("actual", annotation.to_string())),
                );
                binding.type_annotation = None;
            }
            let binding = &binding;
            each.extend(plan.each.iter().cloned());
            ctx.loop_variables
                .push(self.local_definition(binding.definition, &binding.name));
            bindings.push(ast::Statement::Let(Box::new(ast::Let {
                id: body.id,
                definition: binding.definition,
                name: binding.name.clone(),
                type_annotation: binding.type_annotation.clone(),
                pattern: ast::LetPattern::Name(binding.clone()),
                value: plan.binding_value(body.id, binding),
                span: binding.span,
            })));
        }
        let mut iteration = body.clone();
        iteration.statements.splice(0..0, bindings);
        // As in a `while` body, the iteration's values are discarded.
        let mut lowered = self.lower_block(ctx, &iteration, effect_expectation(&iteration.result));
        ctx.hide_locals_from(body_scope);
        ctx.loop_variables.truncate(loop_variables);
        lowered.statements.splice(0..0, each);
        let result = core::mem::replace(&mut lowered.result, no_values(span));
        lowered.statements.push(Statement::Expr(result));
        for plan in plans {
            lowered.statements.push(Statement::Expr(plan.step));
            ctx.note_assignment(plan.state);
        }
        ctx.hide_locals_from(scope);
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements,
                result: Expr::Loop {
                    kind: LoopKind::While,
                    test: Box::new(test),
                    body: Box::new(lowered),
                    span,
                },
                span,
            }),
            cleanup: None,
            span,
        }
    }

    /// Plans a numeric clause, `name from start (to|below|above bound)? (by
    /// step)?`: a counter, with the start, and a bound or step that is not
    /// a constant, in hidden locals evaluated once. The counter steps with
    /// checked `<integer>` arithmetic.
    pub(super) fn plan_numeric_for(
        &mut self,
        ctx: &mut FunctionContext,
        clause: &ast::NumericFor,
        statements: &mut Vec<Statement>,
    ) -> ForPlan {
        let binding = &clause.binding;
        let start = self.lower_for_integer(ctx, "from", &clause.start);
        let counter =
            self.hidden_for_local(ctx, binding, "counter", ValueKind::I64, start, statements);
        let bound = clause.bound.as_ref().map(|(kind, bound)| {
            let value = self.lower_for_integer(ctx, kind.word(), bound);
            (
                *kind,
                self.hidden_for_operand(ctx, binding, "bound", value, statements),
            )
        });
        let step = match &clause.step {
            Some(step) => {
                let value = self.lower_for_integer(ctx, "by", step);
                self.hidden_for_operand(ctx, binding, "step", value, statements)
            }
            None => Expr::ConstI64 {
                value: 1,
                span: clause.span,
            },
        };
        let local = hidden_local(counter, ValueKind::I64, clause.span);
        let compare =
            |lowering: &mut Self, ctx: &mut FunctionContext, op: ast::CompareOp, bound: &Expr| {
                lowering.lower_compare(ctx, op, local.clone(), bound.clone(), clause.span)
            };
        let test = match &bound {
            None => Expr::ConstBool {
                value: true,
                span: clause.span,
            },
            Some((ast::ForBound::Below, bound)) => compare(self, ctx, ast::CompareOp::Lt, bound),
            Some((ast::ForBound::Above, bound)) => compare(self, ctx, ast::CompareOp::Gt, bound),
            Some((ast::ForBound::To, bound)) => match step {
                Expr::ConstI64 { value, .. } if value < 0 => {
                    compare(self, ctx, ast::CompareOp::Ge, bound)
                }
                Expr::ConstI64 { .. } => compare(self, ctx, ast::CompareOp::Le, bound),
                // A step known only at run time picks the direction then.
                _ => {
                    let zero = Expr::ConstI64 {
                        value: 0,
                        span: clause.span,
                    };
                    let down = self.lower_compare(
                        ctx,
                        ast::CompareOp::Lt,
                        step.clone(),
                        zero,
                        clause.span,
                    );
                    Expr::If {
                        condition: Box::new(down),
                        refinement: None,
                        then_branch: Box::new(compare(self, ctx, ast::CompareOp::Ge, bound)),
                        else_branch: Box::new(compare(self, ctx, ast::CompareOp::Le, bound)),
                        span: clause.span,
                    }
                }
            },
        };
        ForPlan {
            test,
            each: Vec::new(),
            value: hidden_for_name(binding, "counter"),
            checked: false,
            step: Expr::AssignLocal {
                local: counter,
                result_kind: ValueKind::I64,
                callable_signature: None,
                value: Box::new(Expr::Binary {
                    site: None,
                    op: BinaryOp::Add,
                    kind: NumericKind::Integer,
                    lhs: Box::new(local),
                    rhs: Box::new(step),
                    span: clause.span,
                }),
                span: clause.span,
            },
            state: counter,
        }
    }

    /// Plans a collection clause, `name in collection`, by the collection's
    /// static class: a vector, table or string the loop reads directly, and
    /// any other collection through the iteration protocol it answers to
    /// `forward-iteration-protocol`. A vector's or table's elements are
    /// `<object>`s, which a variable annotated with another type checks with
    /// `as`; a string's are `<character>`s, checked the same way only under
    /// an annotation a character may not satisfy. Reading these collections
    /// directly is sound because no program can override their kernel
    /// `forward-iteration-protocol` methods.
    pub(super) fn plan_collection_for(
        &mut self,
        ctx: &mut FunctionContext,
        clause: &ast::CollectionFor,
        statements: &mut Vec<Statement>,
    ) -> ForPlan {
        let binding = &clause.binding;
        let span = clause.span;
        let collection = self.lower_expr(ctx, &clause.collection);
        let kind = self.expr_kind(&collection);
        let collection_local =
            self.hidden_for_local(ctx, binding, "collection", kind, collection, statements);
        let c = hidden_local(collection_local, kind, span);
        let int = |value| Expr::ConstI64 { value, span };
        let call = |lowering: &Self, intrinsic, args| Expr::IntrinsicCall {
            intrinsic,
            args,
            result_kind: lowering.intrinsic_result_kind(intrinsic),
            span,
        };
        let element = |lowering: &Self, ctx: &mut FunctionContext| {
            let name = hidden_for_name(binding, "element");
            ctx.add_local(
                lowering.local_definition(binding.definition, &name),
                name,
                ValueKind::Any,
                None,
                span,
            )
        };
        match self.collection_kind(kind) {
            Some(CollectionKind::Vector) => {
                let index = self.hidden_for_local(
                    ctx,
                    binding,
                    "index",
                    ValueKind::I64,
                    int(0),
                    statements,
                );
                let i = hidden_local(index, ValueKind::I64, span);
                let size = call(self, Intrinsic::CollectionSize, vec![c.clone()]);
                let test = self.lower_compare(ctx, ast::CompareOp::Lt, i.clone(), size, span);
                let read = call(self, Intrinsic::VectorElement, vec![c, i.clone()]);
                let local = element(self, ctx);
                ForPlan {
                    test,
                    each: vec![hidden_let(local, read, span)],
                    value: hidden_for_name(binding, "element"),
                    checked: true,
                    step: hidden_increment(index, i, int(1), span),
                    state: index,
                }
            }
            Some(CollectionKind::Table) => {
                let version_value = call(self, Intrinsic::TableVersion, vec![c.clone()]);
                let version = self.hidden_for_local(
                    ctx,
                    binding,
                    "version",
                    ValueKind::I64,
                    version_value,
                    statements,
                );
                let v = hidden_local(version, ValueKind::I64, span);
                let limit_value = call(self, Intrinsic::TablePositions, vec![c.clone()]);
                let limit = self.hidden_for_local(
                    ctx,
                    binding,
                    "limit",
                    ValueKind::I64,
                    limit_value,
                    statements,
                );
                let first = call(
                    self,
                    Intrinsic::TableNextPosition,
                    vec![c.clone(), int(0), v.clone()],
                );
                let position = self.hidden_for_local(
                    ctx,
                    binding,
                    "position",
                    ValueKind::I64,
                    first,
                    statements,
                );
                let p = hidden_local(position, ValueKind::I64, span);
                let test = self.lower_compare(
                    ctx,
                    ast::CompareOp::Lt,
                    p.clone(),
                    hidden_local(limit, ValueKind::I64, span),
                    span,
                );
                let read = call(
                    self,
                    Intrinsic::TablePositionValue,
                    vec![c.clone(), p.clone(), v.clone()],
                );
                let local = element(self, ctx);
                let after = Expr::Binary {
                    site: None,
                    op: BinaryOp::Add,
                    kind: NumericKind::Integer,
                    lhs: Box::new(p),
                    rhs: Box::new(int(1)),
                    span,
                };
                let next = call(self, Intrinsic::TableNextPosition, vec![c, after, v]);
                ForPlan {
                    test,
                    each: vec![hidden_let(local, read, span)],
                    value: hidden_for_name(binding, "element"),
                    checked: true,
                    step: Expr::AssignLocal {
                        local: position,
                        result_kind: ValueKind::I64,
                        callable_signature: None,
                        value: Box::new(next),
                        span,
                    },
                    state: position,
                }
            }
            Some(CollectionKind::String) => {
                // The state is a position the loop makes itself, from the
                // start to the end, so each step reads the character there
                // and the position after it with one decode, and nothing can
                // signal: a string's bytes never change.
                let start = call(
                    self,
                    Intrinsic::Text(TextFunction::StartPosition),
                    vec![c.clone()],
                );
                let position = self.hidden_for_local(
                    ctx,
                    binding,
                    "position",
                    ValueKind::Position,
                    start,
                    statements,
                );
                let end_value = call(
                    self,
                    Intrinsic::Text(TextFunction::EndPosition),
                    vec![c.clone()],
                );
                let end = self.hidden_for_local(
                    ctx,
                    binding,
                    "end",
                    ValueKind::Position,
                    end_value,
                    statements,
                );
                let p = hidden_local(position, ValueKind::Position, span);
                let test = call(
                    self,
                    Intrinsic::PositionCompare(CompareOp::Lt),
                    vec![p.clone(), hidden_local(end, ValueKind::Position, span)],
                );
                let read = call(self, Intrinsic::StringStep, vec![c, p]);
                // The variable is a `<character>`, unless an annotation a
                // character may not satisfy asks for a check: then it is the
                // `<object>` the protocol would give, cast with `as` as a
                // vector's element is, so a mismatch signals as it would.
                // The binding's own `let` reports an annotation that does not
                // resolve, so its diagnostics are not repeated here.
                let unchecked = binding.type_annotation.as_ref().is_none_or(|annotation| {
                    let resolved = self.resolve_type_expr(annotation, &mut Vec::new());
                    resolved.range.is_none()
                        && matches!(resolved.kind, ValueKind::Char | ValueKind::Any)
                });
                let name = hidden_for_name(binding, "element");
                let local = ctx.add_local(
                    self.local_definition(binding.definition, &name),
                    name,
                    if unchecked {
                        ValueKind::Char
                    } else {
                        ValueKind::Any
                    },
                    None,
                    span,
                );
                ForPlan {
                    test,
                    each: vec![hidden_let(local, read, span)],
                    value: hidden_for_name(binding, "element"),
                    checked: !unchecked,
                    step: no_values(span),
                    state: position,
                }
            }
            None => self.plan_protocol_for(ctx, clause, c, statements),
        }
    }

    /// Plans a collection clause over a collection whose class is not a
    /// `<vector>` or `<table>` statically: one `forward-iteration-protocol`
    /// send before the loop, then calls through the callables it answers:
    /// `finished-state?` before each iteration, `current-element` to bind
    /// the variable, and `next-state` after the body.
    pub(super) fn plan_protocol_for(
        &mut self,
        ctx: &mut FunctionContext,
        clause: &ast::CollectionFor,
        collection: Expr,
        statements: &mut Vec<Statement>,
    ) -> ForPlan {
        let binding = &clause.binding;
        let span = clause.span;
        let id = clause.collection.id();
        let function = CollectionFunction::ForwardIterationProtocol;
        let generic = self.collection_generic(function);
        let Some(symbol) = self
            .generic_symbols
            .iter()
            .find(|symbol| symbol.id == generic)
            .cloned()
        else {
            return ForPlan::error(binding, span);
        };
        let send = self.lower_generic_send(ctx, &symbol, vec![collection], function.name(), span);
        let (kinds, sigs) = self.collection_results(function);
        let roles = [
            "state", "limit", "next", "finished", "key", "current", "setter",
        ];
        let locals = roles
            .iter()
            .zip(kinds.iter().zip(sigs))
            .map(|(role, (kind, sig))| {
                let name = hidden_for_name(binding, role);
                ctx.add_local(
                    self.local_definition(binding.definition, &name),
                    name,
                    *kind,
                    sig,
                    binding.span,
                )
            })
            .collect::<Vec<_>>();
        let state = locals[0];
        statements.push(Statement::Let(Let {
            local: state,
            locals,
            value: send,
            span,
        }));
        ctx.allow_assignment(state);
        let name = |role: &str| ast::Expr::Name {
            id,
            name: hidden_for_name(binding, role),
            span,
        };
        let call = |callee: &str, args: Vec<ast::Expr>| ast::Expr::Call {
            id,
            callee: hidden_for_name(binding, callee),
            args,
            keywords: Vec::new(),
            span,
        };
        let finished = call(
            "finished",
            vec![name("collection"), name("state"), name("limit")],
        );
        let finished = self.lower_expr(ctx, &finished);
        let test = Expr::If {
            condition: Box::new(finished),
            refinement: None,
            then_branch: Box::new(Expr::ConstBool { value: false, span }),
            else_branch: Box::new(Expr::ConstBool { value: true, span }),
            span,
        };
        let current = call("current", vec![name("collection"), name("state")]);
        let read = self.lower_expr(ctx, &current);
        let element_name = hidden_for_name(binding, "element");
        let element = ctx.add_local(
            self.local_definition(binding.definition, &element_name),
            element_name,
            ValueKind::Any,
            None,
            span,
        );
        let next = ast::Expr::Assign {
            id,
            name: hidden_for_name(binding, "state"),
            name_span: span,
            value: Box::new(call("next", vec![name("collection"), name("state")])),
            span,
        };
        let step = self.lower_expr(ctx, &next);
        ForPlan {
            test,
            each: vec![hidden_let(element, read, span)],
            value: hidden_for_name(binding, "element"),
            checked: true,
            step,
            state,
        }
    }

    /// Lowers a numeric `for` clause's `start`, `bound` or `step`, which
    /// must be an `<integer>` (an `<i32>` or `<u32>` widens).
    pub(super) fn lower_for_integer(
        &mut self,
        ctx: &mut FunctionContext,
        word: &str,
        expr: &ast::Expr,
    ) -> Expr {
        let value = self.lower_expr_expected(ctx, expr, Some(ValueKind::I64));
        let value = self.narrow(value, ValueKind::I64, None);
        let kinds = self.expr_kinds(&value);
        let kind = self.expr_kind(&value);
        let single = kinds.len() == 1 || result_kinds_contain_error(&kinds);
        if !single || !self.kinds_match(ValueKind::I64, kind) {
            let actual = if single {
                self.kind_name(kind)
            } else {
                self.result_kinds_name(&kinds)
            };
            ctx.diagnostics.push(
                Diagnostic::error(expr.span(), DiagnosticCode::ForClauseTypeMismatch)
                    .with_arg(DiagnosticArg::text("word", word))
                    .with_arg(DiagnosticArg::text("expected", "<integer>"))
                    .with_arg(DiagnosticArg::text("actual", actual)),
            );
            return Expr::Error { span: expr.span() };
        }
        match NumericKind::of(kind) {
            Some(from) => promote_operand(value, from, NumericKind::Integer),
            None => value,
        }
    }

    /// Binds `value` to a new hidden local of kind `kind` for the `for`
    /// variable `binding`, evaluated once before the loop.
    pub(super) fn hidden_for_local(
        &mut self,
        ctx: &mut FunctionContext,
        binding: &ast::LetBinding,
        role: &str,
        kind: ValueKind,
        value: Expr,
        statements: &mut Vec<Statement>,
    ) -> LocalId {
        let name = hidden_for_name(binding, role);
        let span = binding.span;
        let local = ctx.add_local(
            self.local_definition(binding.definition, &name),
            name,
            kind,
            None,
            span,
        );
        statements.push(hidden_let(local, value, span));
        local
    }

    /// A `for` loop's bound or step as the loop reads it: a constant as it
    /// is, anything else from a hidden local evaluated once.
    pub(super) fn hidden_for_operand(
        &mut self,
        ctx: &mut FunctionContext,
        binding: &ast::LetBinding,
        role: &str,
        value: Expr,
        statements: &mut Vec<Statement>,
    ) -> Expr {
        if matches!(value, Expr::ConstI64 { .. } | Expr::Error { .. }) {
            return value;
        }
        let local = self.hidden_for_local(ctx, binding, role, ValueKind::I64, value, statements);
        hidden_local(local, ValueKind::I64, binding.span)
    }

    /// The narrower kind a local tested by `condition` has in the `if`'s
    /// true branch, if any.
    ///
    /// An object class narrows the local to that class. A concrete scalar
    /// class narrows a boxed `<object>` local to the scalar's unboxed kind:
    /// `<integer>` to `i64`, `<double-float>` to `f64`, `<single-float>` to
    /// `f32`. Every value that passes `instance?(x, <integer>)` is an `i64`,
    /// because the runtime has no other `<integer>` representation: a boxed
    /// `<i32>` or `<u32>` is the `<integer>` it denotes, and there are no
    /// big integers yet (overflow signals where they would begin). When they
    /// arrive, this narrowing must stop at a range that fits `i64`.
    ///
    /// A limited integer test, such as `instance?(x, <i32>)`, narrows to
    /// `i64` as well, not to the limited kind: its members are `<integer>`s,
    /// so `x + 1` must keep computing as an `<integer>` (as dispatch on the
    /// boxed value does) rather than trap at the limited type's bound. Flow
    /// typing knows the range and drops the overflow checks it rules out.
    /// Abstract numeric classes have no single representation and do not
    /// narrow.
    pub(super) fn true_branch_refinement(&self, condition: &Expr) -> Option<Refinement> {
        let (value, class) = match condition {
            Expr::InstanceOf { value, class, .. } => (value, Some(*class)),
            Expr::InstanceOfLimited { value, .. } => (value, None),
            Expr::Identical { lhs, rhs, .. } => return identical_refinement(lhs, rhs),
            // `a or b`, as a `select` arm with several keys tests: it refines
            // where both sides refine alike.
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } if matches!(then_branch.as_ref(), Expr::ConstBool { value: true, .. }) => {
                let refinement = self.true_branch_refinement(condition)?;
                return (self.true_branch_refinement(else_branch) == Some(refinement))
                    .then_some(refinement);
            }
            _ => return None,
        };
        let Expr::Local {
            local, result_kind, ..
        } = value.as_ref()
        else {
            return None;
        };
        // Only a boxed value unboxes; a local of any other kind either
        // already has the scalar's kind or can never pass the test.
        let unboxed = |kind: ValueKind| {
            (*result_kind == ValueKind::Any).then_some(Refinement {
                local: *local,
                kind,
            })
        };
        let class = match class {
            None => return unboxed(ValueKind::I64),
            Some(class) if is_unboxed_value_class_in(&self.classes, class) => {
                return self.kind_for_builtin_class(class).and_then(unboxed);
            }
            Some(class) => class,
        };
        let kind = if let ValueKind::Object(actual) = result_kind
            && self.is_same_or_subclass(*actual, class)
        {
            ValueKind::Object(*actual)
        } else {
            ValueKind::Object(class)
        };
        Some(Refinement {
            local: *local,
            kind,
        })
    }
}
