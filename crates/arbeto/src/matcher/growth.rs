//! A left-recursive choice finds the first seed in source order, then
//! retries only the tails preceding it. Each seed or tail is an ordinary
//! body in the matcher. A nested choice returns a match to its enclosing
//! group, never a recursive call to the runner.

use super::{
    BodyFrame, BodyResult, ControlFlow, Environment, ExpectedFragment, Grammar, Hit, Output,
    ParseContext, ParseFailure, RuleFrame, RuleResult, TriviaMode, merge_failure,
};
use crate::grammar::program::{Arm, Group};

pub(super) struct GroupFrame<'p, 'g> {
    group: &'p Group<'g>,
    owner: &'p Grammar<'g>,
    // None marks the outermost group. Nested groups keep the index of
    // the top-level branch even as they grow their own alternatives.
    outer: Option<usize>,
    next: usize,
    phase: Phase<'g>,
}

enum Phase<'g> {
    Seed(Option<ParseFailure<'g>>),
    Grow {
        best: Hit,
        limit: usize,
        before_tail: usize,
    },
}

impl<'p, 'g> GroupFrame<'p, 'g> {
    fn new(group: &'p Group<'g>, owner: &'p Grammar<'g>, outer: Option<usize>) -> Self {
        Self {
            group,
            owner,
            outer,
            next: 0,
            phase: Phase::Seed(None),
        }
    }

    fn branch(&self, index: usize) -> usize {
        // A label on the whole choice makes it one authored alternative.
        self.outer
            .unwrap_or_else(|| if self.group.label.is_some() { 0 } else { index })
    }

    // Accept an ordinary seed or the final result of a nested choice.
    // A cut ends this choice, but must not escape to the enclosing one.
    fn seed(&mut self, result: RuleResult<'g>) -> ControlFlow<RuleResult<'g>> {
        let Phase::Seed(failure) = &mut self.phase else {
            unreachable!()
        };
        match result {
            Ok(best) => {
                self.phase = Phase::Grow {
                    best,
                    limit: self.next - 1,
                    before_tail: 0,
                };
                self.next = 0;
            }
            Err(mut error) if error.committed => {
                error.committed = false;
                return ControlFlow::Break(Err(error));
            }
            Err(error) => merge_failure(failure, error),
        }
        ControlFlow::Continue(())
    }

    fn accept<'s, O: Output<'g, 's>>(
        &mut self,
        context: &mut ParseContext<'_, 'p, 'g, 's, O>,
        rule: &RuleFrame<'p, 'g>,
        mut result: BodyResult<'g>,
    ) -> ControlFlow<RuleResult<'g>> {
        let index = self.next - 1;
        let branch = self.branch(index);
        if let Err(error) = &mut result
            && let Some(trace) = &mut context.explanation
        {
            trace.branch(error, branch);
        }
        match &mut self.phase {
            Phase::Seed(_) => {
                let node = result.map(|mut matched| {
                    matched.branch = branch;
                    matched.alternative_name = self.group.label.or(matched.alternative_name);
                    rule.emit(context, matched)
                });
                self.seed(node)
            }
            Phase::Grow {
                best, before_tail, ..
            } => {
                match result {
                    Ok(mut matched) if matched.end > best.end(context.arena) => {
                        let Arm::Tail { label, .. } = self.group.arms[index] else {
                            unreachable!()
                        };
                        matched.branch = branch;
                        matched.alternative_name = self.group.label.or(label);
                        *best = rule.emit(context, matched);
                        self.next = 0;
                    }
                    Ok(_) => {
                        context.rewind(*before_tail);
                        return ControlFlow::Break(Ok(*best));
                    }
                    Err(mut failure) => {
                        context.rewind(*before_tail);
                        if failure.committed {
                            context.rewind(rule.from);
                            failure.committed = false;
                            return ControlFlow::Break(Err(failure));
                        }
                    }
                }
                ControlFlow::Continue(())
            }
        }
    }
}

/// Resume the innermost group. A completed nested group feeds the next
/// enclosing seed. Only a top-level completion can close the rule.
pub(super) fn advance<'p, 'g, 's, O: Output<'g, 's>>(
    context: &mut ParseContext<'_, 'p, 'g, 's, O>,
    rule: &RuleFrame<'p, 'g>,
    result: Option<BodyResult<'g>>,
) -> ControlFlow<RuleResult<'g>, BodyFrame<'p, 'g>> {
    let (program, definition) = rule.target.program();
    let name = rule.target.rule.name;
    let raw = rule.target.rule.trivia == TriviaMode::Raw || context.in_trivia();
    let base = rule.target.owner;
    let mut frame = if result.is_some() {
        context.growth.pop().expect("active growth group")
    } else {
        let group = definition.growth.as_deref().expect("recursive rule");
        GroupFrame::new(group, base, None)
    };
    let mut done = result.and_then(|matched| frame.accept(context, rule, matched).break_value());
    loop {
        if let Some(node) = done.take() {
            if frame.outer.is_none() {
                return ControlFlow::Break(node);
            }
            frame = context.growth.pop().expect("enclosing group");
            done = frame.seed(node).break_value();
            continue;
        }
        let index = frame.next;
        let limit = match frame.phase {
            Phase::Seed(_) => frame.group.arms.len(),
            Phase::Grow { limit, .. } => limit,
        };
        if index == limit {
            done = Some(match &mut frame.phase {
                Phase::Seed(failure) => Err(failure.take().unwrap_or_else(|| {
                    context.expected_at_source(rule.start, ExpectedFragment::Rule(name), raw)
                })),
                Phase::Grow { best, .. } => Ok(*best),
            });
            continue;
        }
        frame.next += 1;
        let owner = if frame.outer.is_none() && frame.group.label.is_none() {
            base.branch(base.origins(name), index)
        } else {
            frame.owner
        };
        let (body, start) = match (&mut frame.phase, &frame.group.arms[index]) {
            (Phase::Seed(_), Arm::Nested(group)) => {
                let child = GroupFrame::new(group, owner, Some(frame.branch(index)));
                context.growth.push(frame);
                frame = child;
                continue;
            }
            (Phase::Seed(_), Arm::Seed(body)) => (body, rule.start),
            (
                Phase::Grow {
                    best, before_tail, ..
                },
                Arm::Tail { binding, body, .. },
            ) => {
                *before_tail = context.mark();
                if let Hit::Node(node) = *best {
                    context.arena.push_bound_child(node, *binding);
                }
                (body, best.end(context.arena))
            }
            _ => continue,
        };
        let env = Environment {
            owner,
            program,
            bindings: None,
        };
        context.growth.push(frame);
        return ControlFlow::Continue(BodyFrame::new(context, env, body, start, raw));
    }
}
