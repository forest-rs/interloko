//! Retire lookup tables independently of the syntax still needed by the
//! caller. The entire current window must be unreachable by backtracking.

use super::{Guard, Hit, ParseContext, RuleMatch};

// Amortize walking the live memo entries across many calls.
const RETIRE_INTERVAL: usize = 8192;
// Recheck shallow stacks even without new entries. Completing an outer
// iteration can release the window just after an inner one pinned it.
const SHALLOW: usize = 8;

impl ParseContext<'_, '_, '_, '_> {
    pub(super) fn enable_retirement(&mut self) {
        // A batch already recycles the entire arena. Traces and edits
        // keep side tables indexed by the original memo slots.
        if self.output.batch.is_none() && self.reads.is_none() && self.edit.is_none() {
            self.output.retire_at = RETIRE_INTERVAL;
        }
    }

    // Called only after consuming input. Every enclosing rule started
    // before end. Growth can restart a seed or resume at an earlier tail.
    #[cold]
    pub(super) fn retire(&mut self, end: usize, depth: usize) {
        if end == self.source.len()
            || self.in_trivia()
            || !self.growth.is_empty()
            || !self.memo.can_retire_before(end)
        {
            return;
        }
        // Captures and committed alternatives still have output marks,
        // but only retries and predicates can restore an input position.
        for (scanned, mark) in self.checkpoints[..depth].iter().rev().enumerate() {
            match mark.on_failure {
                Guard::Required | Guard::Last | Guard::Committed => {}
                Guard::Retry(_) | Guard::Optional(_) | Guard::Positive | Guard::Negative(_) => {
                    // Pay for a long scan with new entries before trying again.
                    self.output.retire_at = self
                        .memo
                        .len()
                        .saturating_add(scanned.saturating_sub(SHALLOW));
                    return;
                }
            }
        }
        self.preserve_trivia();
        self.memo.retire_before(end);
        self.output.retire_at = RETIRE_INTERVAL;
    }

    fn preserve_trivia(&mut self) {
        if self.memo.trivia.is_empty() {
            return;
        }
        // Custom trivia is opaque. Its helpers return end offsets, while
        // each matched piece owns a token node. Preserve only those IDs,
        // in source order, for the later walk of the winning syntax.
        let rules = &self.memo.rules;
        for &head in &rules.heads {
            let mut index = head;
            while let Some(entry) = rules.entries.get(index) {
                if entry.key.in_trivia
                    && let RuleMatch::Matched(Hit::Node(id)) = entry.value
                {
                    self.arena.trivia.push_back(id);
                    break;
                }
                index = entry.next;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ParseStorage, match_region};
    use crate::{Grammar, SyntaxEvent};
    use alloc::{format, string::String};

    // Make every consuming call a candidate so the exact rollback
    // boundaries are observable even in a three-byte input.
    fn retired(body: &str, input: &str) -> usize {
        let source = format!("rule root = {body}\nrule item = [a]");
        let grammar = Grammar::compile(&source).unwrap();
        let mut storage = ParseStorage::new();
        let mut ctx = storage.start(input, 0, &grammar);
        ctx.output.retire_at = 1;
        let (_, error) = match_region(&mut ctx, "root");
        assert!(error.is_none(), "{body}: {error:?}");
        ctx.memo.base
    }

    #[test]
    fn only_live_input_checkpoints_pin_the_table() {
        assert_eq!(retired("item [b]", "ab"), 1);
        assert_eq!(retired("field:item [b]", "ab"), 1);
        assert_eq!(retired("item [b] | [x]", "ab"), 0);
        assert_eq!(retired("[x] | item [b]", "ab"), 1);
        assert_eq!(retired("^[c] item [b] | [x]", "cab"), 2);
        assert_eq!(retired("(item [b])? [a] [c]", "ac"), 0);
        assert_eq!(retired("&item [a] [b]", "ab"), 0);
        assert_eq!(retired("!(item [x]) [a] [b]", "ab"), 0);
        assert_eq!(retired("item* [b]", "ab"), 1);
    }

    #[test]
    fn growth_and_future_memo_entries_pin_the_window() {
        // Growth retries the seed. A successful lookahead can leave a
        // cached call ahead of the cursor even after its guard is gone.
        assert_eq!(retired("root [z] | item [b]", "ab"), 0);
        assert_eq!(retired("&([a] item) item [a] [b]", "aab"), 0);
    }

    #[test]
    fn wrapped_application_keeps_trivia_after_recycling() {
        let grammar = Grammar::compile(
            "rule trivia raw = [ ]+ #space | [#] [a-z]+ #comment
             rule root = header body `!`
             rule header = `:`
             rule body = series<row>
             rule series<t> = t+
             rule row = &word key:word `;`
             rule word token = [λ] `:`",
        )
        .unwrap();
        let text = format!(" : {} !", "λ :; #note ".repeat(6000));
        let mut parser = grammar.parser();
        let expected = parser.inspect_with_reads("root", &text, 41, |_| {});
        assert!(expected.errors.is_empty());
        let mut parsed = parser.inspect("root", &text, 41);
        assert!(parsed.metrics.memo_entries < expected.metrics.memo_entries / 2);
        assert_eq!(parsed.metrics.memo_hits, expected.metrics.memo_hits);
        assert_eq!(parsed.metrics.memo_misses, expected.metrics.memo_misses);
        assert_eq!(
            parsed.metrics.nodes_recorded,
            expected.metrics.nodes_recorded
        );
        let mut output = String::new();
        let mut comments = 0;
        let work = parser
            .visit("root", &text, 41, |event| {
                if let SyntaxEvent::Token(t) = event {
                    output.push_str(t.text);
                    comments += usize::from(t.alternative_name == Some("comment"));
                }
            })
            .unwrap();
        assert_eq!(comments, 6000);
        assert_eq!(output, text);
        assert_eq!(work, parsed.metrics);
        parsed.metrics = expected.metrics;
        assert!(parsed == expected);

        // A late failure replays diagnostics from the original start.
        let broken = text.trim_end_matches('!');
        let expected = parser.inspect_with_reads("root", broken, 41, |_| {});
        let error = parser
            .visit("root", broken, 41, |_| panic!("premature output"))
            .unwrap_err();
        assert_eq!(expected.errors, [error]);
    }
}
