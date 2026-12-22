//! Emit basic blocks only at jump targets and suspended calls. A return
//! resumes the next block of the caller. Failures resume the nearest retry.

use super::*;

pub(super) fn emit(output: &mut String, rules: &Rules<'_, '_>, root: DeclarationId, entry: usize) {
    let mut code = Body::default();
    let id = root.0;
    code.open(format_args!(
        "\nfn rule_{id}<'s, R: Reducer<'static, 's>>(s: &mut State<'_, 's, R>, emit: bool, stack: &mut ::arbeto::__generated::Stack) -> Step<R::Error> {{"
    ));
    code.open(format_args!(
        "s.drive(stack, {entry}, emit, |s, stack, pc| match pc {{"
    ));
    for rule in rules.values() {
        if let Some(base) = rule.entry {
            emit_rule(&mut code, rules, rule, base);
        }
    }
    code.line("_ => unreachable!(),");
    code.close("})");
    code.close("}");
    output.push_str(&code.text);
}

fn emit_rule(code: &mut Body, rules: &Rules<'_, '_>, rule: &Rule<'_, '_>, base: usize) {
    let target = &rule.target;
    let (program, def) = target.program();
    let addr = |pc| base + (pc - def.body.start);
    let mut starts = BTreeSet::new();
    for pc in def.body.clone() {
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
    let mut pc = def.body.start;
    let mut open = false;
    loop {
        if !open || starts.contains(&pc) {
            if open {
                code.line(format_args!("Ok({})", addr(pc)));
                code.close("}");
            }
            code.open(format_args!("{} => {{", addr(pc)));
            open = true;
        }
        if pc == def.body.end {
            let origin = target.branch(0).0;
            code.line(format_args!(
                "stack.finish(s, {:?}, ({}, {}))",
                target.rule.name, origin.declaration.0, origin.index
            ));
            code.close("}");
            break;
        }
        let op = program.op(pc);
        if rule.operand(code, rules, &mut pc) {
            continue;
        }
        pc += 1;
        match op {
            Op::Call(_) => {
                let child = &rules[&rule.calls[&(pc - 1)].id];
                let emit = rule.visible();
                code.line(format_args!(
                    "stack.call::<_, {}>(s, {}, {}, {emit})",
                    child.check_cycle,
                    child.entry.unwrap(),
                    addr(pc)
                ));
            }
            Op::Commit { end, branch } => {
                code.line("stack.accept();");
                if let Some(branch) = branch {
                    let origin = target.branch(branch).0;
                    code.line(format_args!(
                        "stack.origin(({}, {}));",
                        origin.declaration.0, origin.index
                    ));
                }
                code.line(format_args!("Ok({})", addr(end)));
            }
            Op::Repeat(start) => code.line(format_args!(
                "stack.repeat(s, {}, {})",
                addr(start),
                addr(pc)
            )),
            Op::Choice => continue,
            Op::TryCall { retry, .. }
            | Op::Try(Guard::Retry(retry) | Guard::Optional(retry) | Guard::Negative(retry))
            | Op::Run(Guard::Optional(retry)) => {
                code.line("s.charge(1)?;");
                // The fused TryCall is followed by its original call.
                // Unknown starts keep the normal ordered retry path.
                if matches!(op, Op::TryCall { .. }) {
                    let first = rule.calls[&pc].first;
                    if first != crate::grammar::First::ANY {
                        code.line(format_args!(
                            "if !s.allows({}) {{ return Ok({}); }}",
                            first.0,
                            addr(retry)
                        ));
                    }
                }
                code.line(format_args!("stack.save(s.mark(), Some({}));", addr(retry)));
                continue;
            }
            Op::Try(_) | Op::Run(_) => {
                code.line("s.charge(1)?;");
                code.line("stack.save(s.mark(), None);");
                continue;
            }
            Op::Bind(_) | Op::Accept => {
                code.line("stack.accept();");
                continue;
            }
            Op::Test(positive) => {
                code.line(format_args!("stack.test(s, {positive})?;"));
                continue;
            }
            Op::Label(name) => {
                code.line(format_args!("stack.label({name:?});"));
                continue;
            }
            _ => unreachable!("unsupported operations rejected by linking"),
        }
        code.close("}");
        open = false;
    }
}
