//! Compare recognition dependencies with fresh parses after editing each verb.

mod fixture;
mod measure;

use arbeto::{Grammar, Parser, RuleRead};
use measure::measure_batch;
use std::{collections::HashMap, hint::black_box};

#[derive(Default)]
struct Audit {
    edits: usize,
    compared: usize,
    unaffected: usize,
    shifted: usize,
    stale: usize,
    eof: usize,
}

// This grammar has no parameterized calls. In a grammar with applications
// the argument environment would also be part of a call's identity.
fn key(r: RuleRead) -> (arbeto::DeclarationId, usize, bool) {
    (r.declaration, r.examined.start, r.in_trivia)
}

fn trace(parser: &mut Parser<'_, 'static>, source: &str) -> Vec<RuleRead> {
    let mut calls = Vec::new();
    let grammar = parser.grammar();
    let result = parser.inspect_with_reads("verb", source, 0, |r| {
        let rule = grammar.declaration(r.declaration).unwrap();
        assert!(rule.params.is_empty());
        calls.push(r);
    });
    assert_eq!(result, parser.inspect("verb", source, 0));
    calls
}

impl Audit {
    fn check(
        &mut self,
        parser: &mut Parser<'_, 'static>,
        source: &str,
        old_len: usize,
        original: &[RuleRead],
        pos: usize,
    ) {
        self.edits += 1;
        let mut after = HashMap::new();
        for call in trace(parser, source) {
            // A scan may run again after backtracking. Repeated evaluations
            // at the same position must agree on the match and its reads.
            if let Some(previous) = after.insert(key(call), call) {
                assert_eq!(previous, call);
            }
        }
        // Compare only invocations reached on both paths. Each edit is
        // an insertion or deletes one ASCII byte. The suffix strictly
        // after pos is identical when measured from the end of the verb.
        let shift = |offset: usize| source.len() - (old_len - offset);
        for &before in original {
            if before.examined.start > pos {
                let mut moved = before;
                moved.examined.start = shift(before.examined.start);
                moved.examined.end = shift(before.examined.end);
                moved.matched_end = before.matched_end.map(shift);
                if let Some(&now) = after.get(&key(moved)) {
                    self.shifted += 1;
                    assert_eq!(moved, now, "shifted call changed at {pos} in {source:?}");
                }
                continue;
            }
            let Some(&now) = after.get(&key(before)) else {
                continue;
            };
            self.compared += 1;
            // An edit at the exclusive end matters for a probe of EOF.
            if before.examined.end < pos || (before.examined.end == pos && !before.read_eof) {
                self.unaffected += 1;
                assert_eq!(
                    before, now,
                    "changed outside the read range at {pos} in {source:?}"
                );
            } else if let Some(end) = before.matched_end
                && end <= pos
                && before.matched_end != now.matched_end
            {
                self.stale += 1;
                self.eof += usize::from(before.read_eof && before.examined.end == pos);
            }
        }
    }
}

fn audit(grammar: &Grammar<'static>, verbs: &[(&str, &str)]) {
    let mut parser = grammar.parser();
    let mut audit = Audit::default();
    let mut count = 0;
    let mut failed = 0;
    let mut ahead = 0;
    let mut eof = 0;
    for &(_, body) in verbs {
        let old = trace(&mut parser, body);
        for r in &old {
            count += 1;
            failed += usize::from(r.matched_end.is_none());
            ahead += usize::from(r.matched_end.is_some_and(|end| end < r.examined.end));
            eof += usize::from(r.read_eof);
        }
        if let Some(pos) = body.rfind(';') {
            let mut damaged = body.to_owned();
            damaged.remove(pos);
            audit.check(&mut parser, &damaged, body.len(), &old, pos);
        }
        // Insert parentheses after a name. This can change the
        // result of `builtin | name` without changing the identifier.
        if let Some(pos) = old.iter().find_map(|r| {
            let end = r.matched_end?;
            (grammar.declaration(r.declaration)?.name == "name"
                && end < body.len()
                && !body[end..].trim_start().starts_with('('))
            .then_some(end)
        }) {
            let mut call = body.to_owned();
            call.insert_str(pos, "()");
            audit.check(&mut parser, &call, body.len(), &old, pos);
        }
        let extended = format!("{body}return foo();");
        audit.check(&mut parser, &extended, body.len(), &old, body.len());
    }
    assert!(audit.stale > audit.eof && audit.eof > 0);
    assert!(audit.shifted > 0 && audit.unaffected > 0);
    println!(
        "{count} evaluations, {failed} failures, {ahead} successes with lookahead, {eof} EOF probes"
    );
    println!(
        "{} edits, {} comparable prefix pairs, {} unchanged outside reads",
        audit.edits, audit.compared, audit.unaffected
    );
    println!("{} identical shifted suffix pairs", audit.shifted);
    println!(
        "{} changes missed by consumed bytes alone, including {} at EOF",
        audit.stale, audit.eof
    );
}

fn main() {
    let file = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let verbs = fixture::verbs(&file);
    let grammar = fixture::grammar();
    // The runner builds twice. Run the correctness audit only once.
    if !cfg!(feature = "stats_alloc") {
        audit(&grammar, &verbs);
    }
    for tracing in [false, true] {
        measure_batch(if tracing { "with reads" } else { "ordinary" }, || {
            let mut parser = grammar.parser();
            for &(_, body) in &verbs {
                let tree = if tracing {
                    parser.inspect_with_reads("verb", body, 0, |read| {
                        black_box(read);
                    })
                } else {
                    parser.inspect("verb", body, 0)
                };
                black_box(tree);
            }
        });
    }
}
