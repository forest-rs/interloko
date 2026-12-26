//! Keep successful transitions inside the generated loop. Calls, returns
//! and jumps select the next block directly. Only failures need the driver
//! to find a retry point and restore the parser.

use super::*;

pub(super) fn emit(
    output: &mut String,
    rules: &Rules<'_, '_>,
    root: DeclarationId,
    entry: usize,
    trivia: bool,
) {
    let mut code = Body::default();
    let id = root.0;
    let branch = rules[&Key::Plain(root)].opening == RuleShape::Node;
    code.open(format_args!(
        "\nfn rule_{id}<'s, R: Output<'s>>(s: &mut State<'_, 's, R>, emit: bool, stack: &mut ::arbeto::__generated::Stack) -> Step<R::Error> {{"
    ));
    code.open(format_args!(
        "s.drive::<{branch}>(stack, {entry}, emit, |s, stack, mut pc| {{"
    ));
    code.open("while pc != ::arbeto::__generated::Stack::DONE {");
    code.open("pc = match pc {");
    for rule in rules.values() {
        if let Some(base) = rule.entry {
            emit_rule(
                &mut code,
                rules,
                rule,
                base,
                trivia && rule.key == Key::Plain(root),
            );
        }
    }
    code.line("_ => unreachable!(),");
    code.close("};");
    code.close("}");
    code.line("Ok(())");
    code.close("})");
    code.close("}");
    output.push_str(&code.text);
}

fn emit_rule(
    code: &mut Body,
    rules: &Rules<'_, '_>,
    rule: &Rule<'_, '_>,
    base: usize,
    trivia: bool,
) {
    let target = &rule.target;
    let reduce = rule.reduce;
    let exclude = |code: &mut Body| {
        if !target.rule.excluded_text.is_empty() {
            code.line(format_args!(
                "s.exclude(stack.start(), &{:?})?;",
                target.rule.excluded_text
            ));
        }
    };
    let Some(group) = &rule.growth else {
        emit_body(
            code,
            rules,
            rule,
            base,
            target.program().1.body.clone(),
            |code, branch| {
                exclude(code);
                code.line(format_args!(
                    "stack.finish::<_, {}, {trivia}, {reduce}>(s, {:?}, {}, {:?})?",
                    rule.opening == RuleShape::Inline,
                    target.rule.name,
                    rule.origin(branch),
                    rule.replay,
                ));
            },
        );
        return;
    };

    // On success a seed jumps over all remaining seeds. A successful
    // tail restarts growth from the first tail. Failed tails advance to
    // the next candidate, leaving the best prefix intact.
    let end = base + group.blocks() - 1;
    let grow = base + group.seed_blocks();
    let mut start = base;
    for part in group.seeds.iter().chain(&group.tails) {
        let next = start + part.blocks();
        let seed = start < grow;
        code.open(format_args!("{start} => {{"));
        if !seed {
            code.line(format_args!(
                "if !stack.before_seed({}) {{ pc = {end}; continue; }}",
                part.index
            ));
        }
        code.line("s.charge(1)?;");
        if part.retry {
            code.line(format_args!("stack.save(s.mark(), Some({next}));"));
        }
        code.line(start + 1);
        code.close("}");
        emit_body(
            code,
            rules,
            rule,
            start + 1,
            part.body.clone(),
            |code, _| {
                if let Some(label) = part.label {
                    code.line(format_args!(
                        "stack.label(&({}, {label:?}));",
                        rule.symbols.id(label)
                    ));
                }
                let name = target.rule.name;
                let origin = rule.origin(part.branch);
                if seed {
                    if part.retry {
                        code.line("stack.accept();");
                    }
                    code.line(format_args!(
                        "stack.seed::<_, {reduce}>(s, {name:?}, {origin}, {})?;",
                        part.index
                    ));
                    code.line(grow);
                } else {
                    let binding = part.binding.map(|text| rule.symbols.id(text));
                    code.line(format_args!(
                        "if stack.extend::<_, {reduce}>(s, {name:?}, {origin}, {binding:?})? {{ {grow} }} else {{ {end} }}"
                    ));
                }
            },
        );
        start = next;
    }
    code.open(format_args!("{end} => {{"));
    exclude(code);
    code.line(format_args!("stack.leave(s, {:?})", rule.replay));
    code.close("}");
}

fn emit_body(
    code: &mut Body,
    rules: &Rules<'_, '_>,
    rule: &Rule<'_, '_>,
    base: usize,
    body: core::ops::Range<usize>,
    finish: impl Fn(&mut Body, usize),
) {
    let (program, _) = rule.target.program();
    let addr = |pc| base + (pc - body.start);
    let mut starts = BTreeSet::new();
    for pc in body.clone() {
        match program.op(pc) {
            Op::TryCall { retry: dest, .. }
            | Op::Try(Guard::Retry(dest) | Guard::Optional(dest) | Guard::Negative(dest))
            | Op::Commit { end: dest, .. }
            | Op::Repeat(dest) => {
                starts.insert(dest);
            }
            _ => {}
        }
    }
    let mut pc = body.start;
    let mut open = false;
    loop {
        if !open || starts.contains(&pc) {
            if open {
                code.line(addr(pc));
                code.close("}");
            }
            code.open(format_args!("{} => {{", addr(pc)));
            open = true;
        }
        if pc == body.end {
            finish(code, 0);
            code.close("}");
            break;
        }
        let op = program.op(pc);
        if rule.operand(code, rules, &mut pc) {
            continue;
        }
        let at = pc;
        pc = rule.next(pc);
        match op {
            Op::Call(_) | Op::Apply(_) | Op::Parameter(_) => {
                let child = &rules[&rule.calls[&at].id];
                let emit = rule.visible();
                if let Some(slot) = child.replay {
                    code.line(format_args!(
                        "if {emit} && s.replay({slot})? {{ pc = {}; continue; }}",
                        addr(pc)
                    ));
                }
                code.line(format_args!(
                    "stack.call::<_, {}, {}>(s, {}, {}, {emit})?",
                    child.check_cycle,
                    child.opening == RuleShape::Node,
                    child.entry.unwrap(),
                    addr(pc)
                ));
            }
            Op::Commit { end, branch } => {
                // The last arm falls through to the end of the choice.
                // There is no alternative to save or discard there.
                if pc != end {
                    code.line("stack.accept();");
                }
                if let Some(branch) = branch {
                    // Only a rule-wide choice selects an origin. Return
                    // it directly instead of dispatching to a shared exit.
                    debug_assert_eq!(end, body.end);
                    finish(code, branch);
                    if pc == end {
                        code.close("}");
                        break;
                    }
                } else {
                    code.line(addr(end));
                }
            }
            Op::Repeat(start) => code.line(format_args!(
                "stack.repeat(s, {}, {})?",
                addr(start),
                addr(pc)
            )),
            Op::Choice => continue,
            Op::TryCall { retry, .. }
            | Op::Try(Guard::Retry(retry) | Guard::Optional(retry) | Guard::Negative(retry))
            | Op::Run(Guard::Optional(retry)) => {
                code.line("s.charge(1)?;");
                // A failed leading call takes the retry edge directly.
                // This includes the first probe of a star or optional.
                if let Some(site) = rule.calls.get(&pc)
                    && site.first != crate::grammar::First::ANY
                {
                    code.line(format_args!(
                        "if !s.allows({}) {{ pc = {}; continue; }}",
                        site.first.0,
                        addr(retry)
                    ));
                }
                code.line(format_args!("stack.save(s.mark(), Some({}));", addr(retry)));
                continue;
            }
            Op::Try(Guard::Last) => {
                code.line("s.charge(1)?;");
                continue;
            }
            Op::Try(_) | Op::Run(_) => {
                code.line("s.charge(1)?;");
                code.line("stack.save(s.mark(), None);");
                continue;
            }
            Op::Bind(name) => {
                code.line(format_args!("stack.bind(s, {});", rule.symbols.id(name)));
                continue;
            }
            Op::Accept => {
                code.line("stack.accept();");
                continue;
            }
            Op::Test(_) | Op::KeywordBoundary(_) => {
                let positive = matches!(op, Op::Test(true));
                code.line(format_args!("stack.test(s, {positive})?;"));
                continue;
            }
            Op::Label(name) => {
                code.line(format_args!(
                    "stack.label(&({}, {name:?}));",
                    rule.symbols.id(name)
                ));
                continue;
            }
            _ => unreachable!("unsupported operations rejected by linking"),
        }
        code.close("}");
        open = false;
    }
}
