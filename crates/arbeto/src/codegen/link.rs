//! Resolve each reachable call site once. Peeling off bounded leaves
//! separates ordinary Rust calls from rules that need a continuation.

use super::*;
use crate::grammar::{
    First,
    program::{Arm, CutTarget, Program},
};

// Instantiations have their own generated functions and continuations,
// but syntax and reducer origins always refer to the actual declaration.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Plain(DeclarationId),
    Applied(usize),
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(id) => id.0.fmt(f),
            Self::Applied(i) => write!(f, "app_{i}"),
        }
    }
}

// Keep the lexical caller when a parameter is forwarded to another helper.
#[derive(Clone, Copy)]
struct Argument<'a, 'g> {
    declaration: DeclarationId,
    pc: usize,
    author: &'a Grammar<'g>,
    program: &'a Program<'g>,
    cut: bool,
}

impl<'a, 'g> Rule<'a, 'g> {
    pub fn instruction(&self, pc: usize) -> (&'a Program<'g>, Op<'g>) {
        let (program, _) = self.target.program();
        match program.op(pc) {
            Op::Parameter(i) => {
                let arg = self.args[program.parameter(i).0];
                (arg.program, arg.program.op(arg.pc))
            }
            op => (program, op),
        }
    }

    pub fn next(&self, pc: usize) -> usize {
        let (program, _) = self.target.program();
        match program.op(pc) {
            Op::Apply(index) => program.application(index).end,
            _ => pc + 1,
        }
    }
}

pub(super) type Rules<'a, 'g> = BTreeMap<Key, Rule<'a, 'g>>;

pub(super) struct Site {
    pub id: Key,
    pub first: First,
}

pub(super) struct Rule<'a, 'g> {
    pub key: Key,
    pub symbols: &'a crate::grammar::symbols::Symbols<'g>,
    args: Vec<Argument<'a, 'g>>,
    pub target: ResolvedRule<'a, 'g>,
    pub skip: bool,
    pub reduce: bool,
    pub growth: Option<Growth<'g>>,
    // At entry only a branch needs a placeholder. Tokens can wait until
    // success, and unconditional inline rules only emit their children.
    // The winning alternative still decides the final shape at exit.
    pub opening: RuleShape,
    pub check_cycle: bool,
    pub replay: Option<usize>,
    pub calls: BTreeMap<usize, Site>,
    // Instruction at which to commit and number of live captures above
    // the retry checkpoint. Last alternatives have no retry to disable.
    pub cuts: BTreeMap<usize, usize>,
    // Generated block number for the start of a resumable rule.
    pub entry: Option<usize>,
}

// Seeds and tails use the same lowered operands as the interpreter.
// Keep source indices even though the driver tries seeds and tails separately.
pub(super) struct Growth<'g> {
    pub seeds: Vec<Part<'g>>,
    pub tails: Vec<Part<'g>>,
}

pub(super) struct Part<'g> {
    pub index: u32,
    pub retry: bool,
    pub branch: usize,
    pub label: Option<&'g str>,
    pub binding: Option<&'g str>,
    pub body: core::ops::Range<usize>,
}

impl Part<'_> {
    pub fn blocks(&self) -> usize {
        // One checkpoint and one success block per arm.
        self.body.len() + 2
    }
}

impl Growth<'_> {
    pub fn seed_blocks(&self) -> usize {
        self.seeds.iter().map(Part::blocks).sum()
    }

    pub fn blocks(&self) -> usize {
        // All paths return through the same exit.
        self.seed_blocks() + self.tails.iter().map(Part::blocks).sum::<usize>() + 1
    }
}

fn growth<'g>(target: &ResolvedRule<'_, 'g>) -> Result<Option<Growth<'g>>, GenerateError> {
    let Some(group) = target.program().1.growth.as_deref() else {
        return Ok(None);
    };
    let fail = |kind| unsupported(target.rule.name, kind);
    if matches!(target.rule.shape, RuleShape::Inline | RuleShape::Collapse) {
        return Err(fail("inline or collapsing left recursion"));
    }
    let mut seeds = Vec::new();
    let mut tails = Vec::new();
    for (index, arm) in group.arms.iter().enumerate() {
        let (parts, body, binding, label) = match arm {
            Arm::Seed(body) => (&mut seeds, body, None, None),
            Arm::Tail {
                binding,
                label,
                body,
            } => (&mut tails, body, *binding, *label),
            Arm::Nested(_) => return Err(fail("nested left-recursive choices")),
        };
        parts.push(Part {
            index: u32::try_from(index).map_err(|_| fail("too many alternatives"))?,
            retry: true,
            branch: if group.label.is_some() { 0 } else { index },
            label: group.label.or(label),
            binding,
            body: body.clone(),
        });
    }
    // The final seed has no fallback. Even the final tail has one:
    // a mismatch ordinarily returns the best prefix.
    let last = seeds
        .last_mut()
        .ok_or_else(|| fail("left recursion without a seed"))?;
    last.retry = false;
    Ok(Some(Growth { seeds, tails }))
}

// A single operand can be substituted without capturing local names.
// Carry an explicit cut through forwarding until the operand is matched.
fn arguments<'a, 'g>(
    target: &ResolvedRule<'a, 'g>,
    author: &'a Grammar<'g>,
    args: &[Argument<'a, 'g>],
    site: &crate::grammar::program::Application,
) -> Result<Vec<Argument<'a, 'g>>, GenerateError> {
    let (program, _) = target.program();
    let mut actuals = Vec::new();
    for body in &site.args {
        let bad = || unsupported(target.rule.name, "compound application arguments");
        if body.is_empty()
            || !(body.start + 1..body.end)
                .all(|pc| matches!(program.op(pc), Op::Cut(CutTarget::Return(_))))
        {
            return Err(bad());
        }
        let mut arg = match program.op(body.start) {
            Op::Parameter(i) => args[program.parameter(i).0],
            Op::Match(_) | Op::Call(_) => Argument {
                declaration: target.id,
                pc: body.start,
                author,
                program,
                cut: false,
            },
            _ => return Err(bad()),
        };
        arg.cut |= body.len() > 1;
        actuals.push(arg);
    }
    Ok(actuals)
}

pub(super) fn link<'a, 'g>(
    grammar: &'a Grammar<'g>,
    roots: impl IntoIterator<Item = ResolvedRule<'a, 'g>>,
) -> Result<Rules<'a, 'g>, GenerateError> {
    let mut pending = Vec::new();
    let mut entries = BTreeSet::new();
    for root in roots {
        let key = Key::Plain(root.id);
        entries.insert(key);
        pending.push((key, root, Vec::<Argument<'a, 'g>>::new()));
    }
    pending.reverse();
    let mut instances = BTreeMap::new();
    let mut rules = Rules::new();
    let mut callers: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut remaining = BTreeMap::new();
    let mut ready = Vec::new();
    while let Some((id, target, args)) = pending.pop() {
        if rules.contains_key(&id) {
            continue;
        }
        let fail = |kind| unsupported(target.rule.name, kind);
        let (program, def) = target.program();
        let growth = match id {
            Key::Plain(_) => growth(&target)?,
            Key::Applied(_) => None,
        };
        if target.rule.params.len() != args.len() {
            return Err(fail("parameters"));
        }
        let mut author = target.owner;
        let mut calls = BTreeMap::new();
        let mut cuts = BTreeMap::new();
        let mut choices = Vec::new();
        let mut retry_arm = false;
        // Inline children can go straight into their parent only if no
        // winning alternative can require an addressable syntax node.
        let mut opening = match shape(id, &target) {
            RuleShape::Token => RuleShape::Token,
            RuleShape::Inline if !entries.contains(&id) && !target.branch(0).1 => RuleShape::Inline,
            _ => RuleShape::Node,
        };
        // Link either the ordinary body or the already lowered seed and
        // tail ranges. Do not link the removed self call as a real edge.
        let mut parts = growth.iter().flat_map(|g| g.seeds.iter().chain(&g.tails));
        let mut pcs = if growth.is_some() {
            0..0
        } else {
            def.body.clone()
        };
        loop {
            let Some(pc) = pcs.next() else {
                let Some(part) = parts.next() else { break };
                let origins = target.owner.origins(target.rule.name);
                retry_arm = part.retry;
                author = target.owner.branch(origins, part.branch);
                pcs = part.body.clone();
                continue;
            };
            match program.op(pc) {
                Op::TryCall { .. } | Op::Try(Guard::Retry(_)) => choices.push(true),
                Op::Try(Guard::Last) => choices.push(false),
                Op::Commit { .. } => {
                    choices.pop();
                }
                Op::Cut(CutTarget::Choice(offset)) if choices.last() == Some(&true) => {
                    cuts.insert(pc, offset);
                }
                Op::Cut(CutTarget::Return(offset)) if retry_arm => {
                    cuts.insert(pc, offset);
                }
                _ => {}
            }
            let mut caller = author;
            let op = match program.op(pc) {
                Op::Parameter(i) => {
                    let (index, scope) = program.parameter(i);
                    let arg = args[index];
                    // Commit at the continuation, after the substituted
                    // operand succeeds, including a resumed or replayed call.
                    if arg.cut
                        && let CutTarget::Choice(offset) = scope.cut
                        && choices.last() == Some(&true)
                    {
                        cuts.insert(pc + 1, offset);
                    }
                    caller = arg.author;
                    arg.program.op(arg.pc)
                }
                op => op,
            };
            match op {
                Op::Apply(index) => {
                    let site = program.application(index);
                    pcs.start = site.end;
                    let (scope, slot) = site
                        .call
                        .target(grammar, author)
                        .ok_or_else(|| fail("unresolved application"))?;
                    let child = scope
                        .resolve_call(slot)
                        .ok_or_else(|| fail("unresolved application"))?;
                    let actuals = arguments(&target, author, &args, site)?;
                    let key = (
                        child.id,
                        actuals
                            .iter()
                            .map(|a| (a.declaration, a.pc, a.cut))
                            .collect::<Vec<_>>(),
                    );
                    let next = Key::Applied(instances.len());
                    let instance = *instances.entry(key).or_insert(next);
                    if instances.len() > 4096 {
                        return Err(fail("more than 4096 specializations"));
                    }
                    calls.insert(
                        pc,
                        Site {
                            id: instance,
                            first: First::ANY,
                        },
                    );
                    callers.entry(instance).or_default().push(id);
                    pending.push((instance, child, actuals));
                }
                Op::Label(_) if opening == RuleShape::Inline => opening = RuleShape::Node,
                Op::Commit {
                    branch: Some(i), ..
                } if opening == RuleShape::Inline && target.branch(i).1 => {
                    opening = RuleShape::Node;
                }
                Op::Branch(distance) => author = target.owner.author(distance),
                Op::Call(call) => {
                    let (scope, slot) = call
                        .target(grammar, caller)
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
                            id: Key::Plain(child.id),
                            first,
                        },
                    );
                    callers.entry(Key::Plain(child.id)).or_default().push(id);
                    pending.push((Key::Plain(child.id), child, Vec::new()));
                }
                Op::Missing(_) | Op::MissingOperand(_) | Op::Fail => {
                    return Err(fail("unresolved operands"));
                }
                _ => {}
            }
        }
        // Growing rules resume even if all their operands are direct calls.
        remaining.insert(id, calls.len() + usize::from(growth.is_some()));
        if calls.is_empty() && growth.is_none() {
            ready.push(id);
        }
        let skip = skips(grammar, &target);
        rules.insert(
            id,
            Rule {
                key: id,
                symbols: grammar.symbols(),
                args,
                target,
                growth,
                skip,
                reduce: true,
                opening,
                check_cycle: true,
                replay: None,
                calls,
                cuts,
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
            if let Some(rule) = rules.get_mut(&Key::Plain(id)) {
                rule.check_cycle = false;
            }
        }
    }
    let mut next = 0;
    for id in remaining.keys() {
        let rule = rules.get_mut(id).unwrap();
        rule.entry = Some(next);
        next += rule
            .growth
            .as_ref()
            .map_or_else(|| rule.target.program().1.body.len() + 1, Growth::blocks);
    }
    select_replay(&mut rules);
    Ok(rules)
}

// Plain applications splice their children even without an inline modifier.
pub(super) fn shape(key: Key, target: &ResolvedRule<'_, '_>) -> RuleShape {
    match (key, target.rule.shape) {
        (Key::Applied(_), RuleShape::Node) => RuleShape::Inline,
        (_, shape) => shape,
    }
}

// A choice can reach the same rule through two chains of leading calls.
// Retain just the convergence point, not every rule below it. Missing a
// path here costs work but never affects recognition.
fn select_replay(rules: &mut Rules<'_, '_>) {
    let mut edges = BTreeMap::new();
    for rule in rules.values().filter(|r| r.entry.is_some()) {
        let (program, def) = rule.target.program();
        // Growth runs the lowered seed ranges. The original body contains
        // unlinked calls, including the leading self references.
        let mut starts = if let Some(growth) = &rule.growth {
            growth.seeds.iter().map(|seed| seed.body.clone()).collect()
        } else {
            alloc::vec![def.body.clone()]
        };
        let mut seen = BTreeSet::new();
        let mut heads = Vec::new();
        while let Some(range) = starts.pop() {
            let end = range.end;
            for pc in range {
                if !seen.insert(pc) {
                    break;
                }
                if let Some(site) = rule.calls.get(&pc) {
                    if rules[&site.id].entry.is_some() {
                        heads.push(site.id);
                    }
                    break;
                }
                match program.op(pc) {
                    Op::TryCall { retry, .. }
                    | Op::Try(Guard::Retry(retry) | Guard::Optional(retry)) => {
                        starts.push(retry..end)
                    }
                    Op::Choice | Op::Branch(_) | Op::Try(_) => {}
                    _ => break,
                }
            }
        }
        edges.insert(rule.key, heads);
    }
    let mut shared = BTreeSet::new();
    for heads in edges.values().filter(|heads| heads.len() > 1) {
        let mut pending = heads.clone();
        let mut visited = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if visited.insert(id) {
                pending.extend_from_slice(&edges[&id]);
            } else if !rules[&id].check_cycle {
                shared.insert(id);
            }
        }
    }
    // Each slot retains one outcome with at most 512 syntax entries.
    // Keep the storage limit independent of grammar size.
    for (slot, id) in shared.into_iter().take(8).enumerate() {
        rules.get_mut(&id).unwrap().replay = Some(slot);
    }
}
