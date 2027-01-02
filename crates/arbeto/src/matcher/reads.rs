//! Optional recognition tracing. The normal memo entries stay unchanged.

use alloc::vec::Vec;

use crate::{DeclarationId, Span};

/// Input examined by a single evaluation during [`crate::Parser::inspect_with_reads`].
///
/// This describes recognition in the original grammar and calling context.
/// Identical bytes alone do not establish that two calls can share a result.
/// Applications can have different arguments and a declaration can be reached
/// through different dialects or trivia policies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RuleRead {
    /// Effective declaration invoked, before selection of a winning branch.
    pub declaration: DeclarationId,
    /// Absolute byte range from the call position (before trivia) through
    /// the furthest probe. This conservative range includes failed branches,
    /// lookahead, and cached child reads. Ends on a UTF-8 boundary.
    pub examined: Span,
    /// Absolute position after success, or `None` if the call failed.
    /// This can precede `examined.end` even for a successful match.
    pub matched_end: Option<usize>,
    /// The call also probed the end of input at `examined.end`.
    /// Inserting there can invalidate the result.
    pub read_eof: bool,
    /// The evaluation was part of an implicit custom trivia match.
    pub in_trivia: bool,
}

/// Recognition work attributed to a declaration by [`crate::Parser::profile`].
///
/// Each evaluation includes its children, even those abandoned by backtracking.
/// Byte counts sum the lengths of [`RuleRead::examined`] ranges, so they can
/// overlap. They measure the reach of a decision, not memory traffic or time.
/// Counters saturate at [`usize::MAX`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RuleProfile {
    /// Resolve this in the grammar that was profiled with [`crate::Grammar::declaration`].
    pub declaration: DeclarationId,
    /// Completed evaluations, excluding memo hits and first-byte rejections.
    pub evaluations: usize,
    /// Evaluations that did not match.
    pub failures: usize,
    /// Cached results reused, including cached failures.
    pub memo_hits: usize,
    /// Total bytes examined across evaluations.
    pub examined_bytes: usize,
    /// Bytes examined by failed evaluations alone.
    pub failed_bytes: usize,
    /// Bytes examined beyond the matched end on successful evaluations.
    pub lookahead_bytes: usize,
}

impl RuleProfile {
    pub(super) fn new(index: usize) -> Self {
        Self {
            declaration: DeclarationId(index),
            evaluations: 0,
            failures: 0,
            memo_hits: 0,
            examined_bytes: 0,
            failed_bytes: 0,
            lookahead_bytes: 0,
        }
    }

    fn observe(&mut self, read: RuleRead) {
        self.evaluations = self.evaluations.saturating_add(1);
        let bytes = read.examined.end - read.examined.start;
        self.examined_bytes = self.examined_bytes.saturating_add(bytes);
        if let Some(end) = read.matched_end {
            self.lookahead_bytes = self.lookahead_bytes.saturating_add(read.examined.end - end);
        } else {
            self.failures = self.failures.saturating_add(1);
            self.failed_bytes = self.failed_bytes.saturating_add(bytes);
        }
    }
}

pub(super) enum Sink<'a> {
    Index,
    Reads(&'a mut dyn FnMut(RuleRead)),
    Profile(&'a mut [RuleProfile]),
}

/// Keep only one high-water mark per active evaluation. Returning to
/// a caller merges it even on failure. Backtracking never rewinds reads.
/// One past the slice length encodes a probe of EOF, separately from
/// matching the very last byte. All internal positions are relative.
pub(super) struct Trace<'a, 's> {
    source: &'s str,
    offset: usize,
    sink: Sink<'a>,
    end: usize,
    pub(super) memo: &'a mut Buffers,
}

#[derive(Default)]
pub(super) struct Buffers {
    callers: Vec<(usize, usize)>,
    // Indexed like the corresponding memo tables. Rules reserve a slot
    // on entry, applications on return, trivia at the first skipped byte.
    pub(super) rules: Vec<usize>,
    pub(super) applications: Vec<usize>,
    pub(super) trivia: Vec<usize>,
}

impl<'a, 's> Trace<'a, 's> {
    pub(super) fn new(
        source: &'s str,
        offset: usize,
        sink: Sink<'a>,
        memo: &'a mut Buffers,
    ) -> Self {
        // A callback can unwind with unfinished evaluations on the stack.
        memo.callers.clear();
        memo.rules.clear();
        memo.applications.clear();
        memo.trivia.clear();
        Self {
            source,
            offset,
            sink,
            end: 0,
            memo,
        }
    }

    pub(super) fn hit(&mut self, id: DeclarationId) {
        if let Sink::Profile(rows) = &mut self.sink {
            let row = &mut rows[id.index()];
            row.memo_hits = row.memo_hits.saturating_add(1);
        }
    }

    pub(super) fn through(&mut self, end: usize) {
        self.end = self.end.max(end);
    }

    pub(super) fn begin(&mut self, start: usize) {
        self.memo.callers.push((start, self.end));
        self.end = start;
    }

    fn pop(&mut self) -> (usize, usize) {
        let (start, caller) = self.memo.callers.pop().expect("active recognition");
        let end = self.end;
        self.through(caller);
        (start, end)
    }

    pub(super) fn finish(
        &mut self,
        declaration: DeclarationId,
        matched_end: Option<usize>,
        in_trivia: bool,
    ) -> (usize, usize) {
        let (start, end) = self.pop();
        debug_assert!(matched_end.is_none_or(|matched| matched <= end));
        let read = || RuleRead {
            declaration,
            examined: Span::new(
                self.offset + start,
                self.offset + self.source.ceil_char_boundary(end),
            ),
            matched_end: matched_end.map(|pos| self.offset + pos),
            read_eof: end > self.source.len(),
            in_trivia,
        };
        match &mut self.sink {
            Sink::Reads(emit) => emit(read()),
            Sink::Profile(rows) => rows[declaration.index()].observe(read()),
            Sink::Index => {}
        }
        (start, end)
    }

    pub(super) fn inside_call(&self) -> bool {
        !self.memo.callers.is_empty()
    }

    pub(super) fn finish_trivia(&mut self, position: usize) {
        let (start, end) = self.pop();
        debug_assert_eq!(position, start);
        if self.memo.trivia.len() <= position {
            self.memo.trivia.resize(position + 1, 0);
        }
        self.memo.trivia[position] = end;
    }

    // On a literal mismatch, the first unequal byte (or EOF) suffices.
    pub(super) fn literal(&mut self, start: usize, value: &str, caseless: bool, matched: bool) {
        if !matched {
            let rest = &self.source.as_bytes()[start..];
            let equal = rest
                .iter()
                .zip(value.as_bytes())
                .take_while(|(a, b)| {
                    if caseless {
                        a.eq_ignore_ascii_case(b)
                    } else {
                        a == b
                    }
                })
                .count();
            if equal < value.len() {
                self.through(start + equal + 1);
                return;
            }
        }
        self.through(start + value.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Grammar, TriviaPolicy};

    // All comparisons include syntax, absolute spans, errors and work counters.
    fn trace(grammar: &Grammar<'_>, input: &str) -> Vec<RuleRead> {
        let mut events = Vec::new();
        let mut parser = grammar.parser();
        let observed = parser.inspect_with_reads("root", input, 19, |e| events.push(e));
        assert_eq!(observed, parser.inspect("root", input, 19));
        for read in &events {
            assert!(
                input
                    .get(read.examined.start - 19..read.examined.end - 19)
                    .is_some()
            );
            assert!(!read.read_eof || read.examined.end == 19 + input.len());
        }
        events
    }

    fn named(grammar: &Grammar<'_>, reads: &[RuleRead], name: &str) -> RuleRead {
        *reads
            .iter()
            .find(|r| grammar.declaration(r.declaration).unwrap().name == name)
            .unwrap_or_else(|| panic!("no read for {name}: {reads:?}"))
    }

    #[test]
    fn consumed_bytes_and_eof_dependencies_are_distinct() {
        for (expr, source, matched, examined, eof) in [
            ("`!`", "!", Some(1), 1, false),
            ("`if`", "if", Some(2), 2, false),
            ("`if`", "if?", Some(2), 2, false),
            ("`if`", "ifπ", Some(2), 2, false),
            ("k`if`", "if", Some(2), 2, true),
            ("k`if`", "if?", None, 3, false),
            ("k`if`", "ifπ", Some(2), 4, false),
            ("i`if`", "IF", Some(2), 2, false),
            ("i`if`", "I", None, 1, true),
            ("`abcd`", "abλxy", None, 4, false),
            ("[π]", "π", Some(2), 2, false),
            ("[π]", "ρ", None, 2, false),
            ("[a] ![b]", "a", Some(1), 1, true),
            ("[a] &[b]", "ab", Some(1), 2, false),
            ("[a] [b]?", "aλ", Some(1), 3, false),
            ("[a] [b]*", "abbb", Some(4), 4, true),
            ("until(`*/`)", "ab*/c", Some(2), 4, false),
            ("until(`end`)", "ending end!", Some(0), 3, false),
            ("until(`*/`)", "ab*", Some(3), 3, true),
        ] {
            let source_rule =
                alloc::format!("rule root raw = {expr}\nrule word-char raw = [A-Za-z?]");
            let grammar = Grammar::compile(&source_rule).unwrap();
            let reads = trace(&grammar, source);
            let read = named(&grammar, &reads, "root");
            assert_eq!(
                read.examined,
                Span::new(19, 19 + examined),
                "{expr} on {source}"
            );
            assert_eq!(
                read.matched_end,
                matched.map(|i| 19 + i),
                "{expr} on {source}"
            );
            assert_eq!(read.read_eof, eof, "{expr} on {source}");
        }
    }

    #[test]
    fn an_append_can_invalidate_a_successful_negative_predicate() {
        let grammar = Grammar::compile(
            "rule root = bare | call
             rule bare = [a] !`(`
             rule call = [a] `(` `)`",
        )
        .unwrap()
        .with_trivia_policy(TriviaPolicy::None);
        let before = trace(&grammar, "a");
        let after = trace(&grammar, "a()");
        for rule in ["root", "bare"] {
            let read = named(&grammar, &before, rule);
            assert_eq!(read.matched_end, Some(20));
            assert!(read.read_eof);
        }
        assert_eq!(named(&grammar, &after, "bare").matched_end, None);
        assert_eq!(named(&grammar, &after, "root").matched_end, Some(22));
    }

    #[test]
    fn failed_and_successful_memo_hits_both_extend_the_new_caller() {
        for callee in ["child", "id<child>"] {
            for (expr, predicate) in [("[a] &`bc!`", "&"), ("`abc?`", "!")] {
                let source = alloc::format!(
                    "rule root = {predicate}{callee} wrapper
                     rule wrapper = {callee} | [a]
                     rule child = {expr}
                     rule id<t> = t"
                );
                let grammar = Grammar::compile(&source)
                    .unwrap()
                    .with_trivia_policy(TriviaPolicy::None);
                let reads = trace(&grammar, "abc!xx");
                let wrapper = named(&grammar, &reads, "wrapper");
                assert_eq!(wrapper.examined, Span::new(19, 23));
                assert_eq!(wrapper.matched_end, Some(20));
                assert_eq!(
                    named(&grammar, &reads, "child").matched_end,
                    (predicate == "&").then_some(20)
                );
                let (parse, rows) = grammar.parser().profile("root", "abc!xx", 19);
                assert_eq!(parse, grammar.parser().inspect("root", "abc!xx", 19));
                assert_eq!(
                    rows.iter().map(|r| r.evaluations).sum::<usize>(),
                    reads.len()
                );
                assert_eq!(
                    rows.iter().map(|r| r.memo_hits).sum::<usize>(),
                    parse.metrics.memo_hits
                );
                let cached = if callee == "child" { "child" } else { "id" };
                let row = rows
                    .iter()
                    .find(|r| r.declaration == named(&grammar, &reads, cached).declaration)
                    .unwrap();
                assert_eq!(row.memo_hits, 1);
                assert_eq!(row.evaluations, 1);
                assert_eq!(row.examined_bytes, 4);
                assert_eq!(row.failures, usize::from(predicate == "!"));
                assert_eq!(row.failed_bytes, if predicate == "!" { 4 } else { 0 });
                assert_eq!(row.lookahead_bytes, if predicate == "&" { 3 } else { 0 });
                // No event on a cache hit, including the failed application.
                assert_eq!(
                    reads.len(),
                    if callee == "child" { 3 } else { 4 },
                    "{source}"
                );
            }
        }
    }

    #[test]
    fn speculative_work_stays_local_to_the_enclosing_call() {
        let grammar = Grammar::compile(
            "rule root = `abcz` | short
             rule short = [a] ending?
             rule ending = [!]",
        )
        .unwrap()
        .with_trivia_policy(TriviaPolicy::None);
        let reads = trace(&grammar, "abcd");
        // The optional ending is rejected by its first-byte prediction.
        assert_eq!(reads.len(), 2);
        assert_eq!(named(&grammar, &reads, "short").examined, Span::new(19, 21));
        assert_eq!(named(&grammar, &reads, "root").examined, Span::new(19, 23));
    }

    #[test]
    fn predicted_retries_restore_input_and_pending_children_after_progress() {
        let grammar = Grammar::compile(
            "rule root = prefix wrong | (prefix wrong)? prefix
             rule prefix = [a]
             rule wrong = [x]
             rule trivia raw = [_]+",
        )
        .unwrap();
        let reads = trace(&grammar, "_a__z");
        let root = named(&grammar, &reads, "root");
        assert_eq!(root.matched_end, Some(21));
        assert_eq!(root.examined, Span::new(19, 24));
        let tree = grammar.parser().inspect("root", "_a__z", 19);
        assert_eq!(tree.matched().unwrap().named_children().count(), 1);
        assert_eq!(tree.errors[0].span, Span::new(23, 24));
    }

    #[test]
    fn cached_trivia_includes_the_failed_probe_after_its_last_piece() {
        let grammar = Grammar::compile(
            "rule root raw = &word again
             rule word = [a]
             rule again = [a]
             rule trivia raw = `_` | `abc!`",
        )
        .unwrap();
        let reads = trace(&grammar, "_abc?");
        let again = named(&grammar, &reads, "again");
        assert_eq!(again.examined, Span::new(19, 24));
        assert_eq!(again.matched_end, Some(21));
        assert!(reads.iter().any(|r| r.in_trivia && r.matched_end.is_none()));
        let default = Grammar::compile("rule root = `/`").unwrap();
        let slash = trace(&default, "/");
        assert!(slash[0].read_eof);
        let line = trace(&default, "//λ\n/x");
        assert_eq!(line[0].examined, Span::new(19, 26));
    }

    #[test]
    fn token_runs_and_failed_growth_keep_the_stopping_read() {
        let grammar = Grammar::compile(
            "rule root = root `+` number | number
             rule number token raw = [0-9]+",
        )
        .unwrap();
        let reads = trace(&grammar, "11+2+");
        let root = named(&grammar, &reads, "root");
        assert_eq!(root.matched_end, Some(23));
        assert_eq!(root.examined, Span::new(19, 24));
        assert!(root.read_eof);
        assert_eq!(
            named(&grammar, &reads, "number").examined,
            Span::new(19, 22)
        );
    }
}
