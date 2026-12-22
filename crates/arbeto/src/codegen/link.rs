//! Resolve each reachable call site once. Peeling off bounded leaves
//! separates ordinary Rust calls from rules that need a continuation.

use super::*;
use crate::grammar::First;

pub(super) type Rules<'a, 'g> = BTreeMap<DeclarationId, Rule<'a, 'g>>;

pub(super) struct Site {
    pub id: DeclarationId,
    pub first: First,
}

pub(super) struct Rule<'a, 'g> {
    pub target: ResolvedRule<'a, 'g>,
    pub skip: bool,
    // At entry only a branch needs a placeholder. Tokens can wait until
    // success, and unconditional inline rules only emit their children.
    // The winning alternative still decides the final shape at exit.
    pub opening: RuleShape,
    pub check_cycle: bool,
    pub calls: BTreeMap<usize, Site>,
    // Generated block number for the start of a resumable rule.
    pub entry: Option<usize>,
}

pub(super) fn link<'a, 'g>(
    grammar: &'a Grammar<'g>,
    root: ResolvedRule<'a, 'g>,
) -> Result<Rules<'a, 'g>, GenerateError> {
    let root_id = root.id;
    let mut pending = alloc::vec![root];
    let mut rules = Rules::new();
    let mut callers: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut remaining = BTreeMap::new();
    let mut ready = Vec::new();
    while let Some(target) = pending.pop() {
        let id = target.id;
        if rules.contains_key(&id) {
            continue;
        }
        let fail = |kind| unsupported(target.rule.name, kind);
        let (program, def) = target.program();
        if def.growth.is_some() {
            return Err(fail("left recursion"));
        }
        if !target.rule.params.is_empty() {
            return Err(fail("parameters"));
        }
        if !target.rule.excluded_text.is_empty() {
            return Err(fail("excluded text"));
        }
        let mut author = target.owner;
        let mut calls = BTreeMap::new();
        // Inline children can go straight into their parent only if no
        // winning alternative can require an addressable syntax node.
        let mut opening = match target.rule.shape {
            RuleShape::Token => RuleShape::Token,
            RuleShape::Inline if id != root_id && !target.branch(0).1 => RuleShape::Inline,
            _ => RuleShape::Node,
        };
        for pc in def.body.clone() {
            match program.op(pc) {
                Op::Label(_) if opening == RuleShape::Inline => opening = RuleShape::Node,
                Op::Commit {
                    branch: Some(i), ..
                } if opening == RuleShape::Inline && target.branch(i).1 => {
                    opening = RuleShape::Node;
                }
                Op::Branch(distance) => author = target.owner.author(distance),
                Op::Call(call) => {
                    let (scope, slot) = call
                        .target(grammar, author)
                        .ok_or_else(|| fail("unresolved call"))?;
                    let child = scope
                        .resolve_call(slot)
                        .ok_or_else(|| fail("unresolved call"))?;
                    // The retry guard runs before the callee skips trivia.
                    // A possible trivia byte must always try the call.
                    let mut first = scope.prediction(slot, grammar).0;
                    if skips(grammar, &child) {
                        first.0 |= grammar.trivia_first().0;
                    }
                    calls.insert(
                        pc,
                        Site {
                            id: child.id,
                            first,
                        },
                    );
                    callers.entry(child.id).or_default().push(id);
                    pending.push(child);
                }
                Op::Cut(_) => return Err(fail("cuts")),
                Op::Apply(_) | Op::Parameter(_) => return Err(fail("applications")),
                Op::Missing(_) | Op::MissingOperand(_) | Op::Fail => {
                    return Err(fail("unresolved operands"));
                }
                _ => {}
            }
        }
        remaining.insert(id, calls.len());
        if calls.is_empty() {
            ready.push(id);
        }
        let skip = skips(grammar, &target);
        rules.insert(
            id,
            Rule {
                target,
                skip,
                opening,
                check_cycle: true,
                calls,
                entry: None,
            },
        );
    }

    // Each round removes one level of the call graph. What remains
    // includes cycles, their callers, and excessively deep static chains.
    for _ in 0..64 {
        if ready.is_empty() {
            break;
        }
        for id in core::mem::take(&mut ready) {
            remaining.remove(&id);
            for caller in callers.remove(&id).unwrap_or_default() {
                let count = remaining.get_mut(&caller).unwrap();
                *count -= 1;
                if *count == 0 {
                    ready.push(caller);
                }
            }
        }
    }
    if !remaining.is_empty() {
        for id in grammar.cycle_free_prefixes() {
            if let Some(rule) = rules.get_mut(&id) {
                rule.check_cycle = false;
            }
        }
    }
    let mut next = 0;
    for id in remaining.keys() {
        let rule = rules.get_mut(id).unwrap();
        rule.entry = Some(next);
        next += rule.target.program().1.body.len() + 1;
    }
    Ok(rules)
}
