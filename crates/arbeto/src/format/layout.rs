//! Resolve the layouts offered by a language. Only the caller knows which
//! alternatives are legal or whether a comment forces a break.

use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};
use core::ops::Range;

/// Default work limit per formatted item.
pub const DEFAULT_BUDGET: usize = 250_000;

/// Handle to a layout. Use only with the [`Docs`] that created it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Doc(usize);

#[derive(Clone)]
enum Node<'s> {
    Text(&'s str),
    Line,
    Nest(usize, Doc),
    Choice(Doc, Doc),
    Concat(Doc, Range<usize>),
}

struct Entry<'s> {
    node: Node<'s>,
    references: u8,
}

/// Arena of alternative layouts for one formatting operation.
/// Build a document from its leaves up. Multiple layouts may share children.
#[derive(Default)]
pub struct Docs<'s> {
    nodes: Vec<Entry<'s>>,
    children: Vec<Doc>,
}

/// How to choose between alternative layouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Strategy {
    /// Commit to a layout before considering the following text.
    Local,
    /// Keep tradeoffs until the entire item has been considered.
    Optimal,
}

/// Output and search costs for one layout.
#[derive(Default)]
pub struct Report {
    /// None means the caller must preserve the item. Never return a prefix.
    pub text: Option<String>,
    /// Evaluations, candidate combinations and bytes processed.
    pub work: usize,
    /// Largest number of retained alternatives for a single subproblem.
    pub peak: usize,
    /// Shared subproblems answered from this resolution's cache.
    pub hits: usize,
}

impl<'s> Docs<'s> {
    fn push(&mut self, node: Node<'s>) -> Doc {
        let id = Doc(self.nodes.len());
        self.nodes.push(Entry {
            node,
            references: 0,
        });
        id
    }

    fn refer(&mut self, doc: Doc) {
        let entry = &mut self.nodes[doc.0];
        entry.references = entry.references.saturating_add(1);
    }

    /// Insert text verbatim, preserving internal whitespace.
    pub fn text(&mut self, text: &'s str) -> Doc {
        self.push(Node::Text(text))
    }

    /// Break the line and apply the current indentation.
    pub fn line(&mut self) -> Doc {
        self.push(Node::Line)
    }

    /// Indent line breaks introduced inside this body. Verbatim text keeps
    /// its own whitespace, including any internal newlines.
    pub fn nest(&mut self, spaces: usize, body: Doc) -> Doc {
        self.refer(body);
        self.push(Node::Nest(spaces, body))
    }

    /// Lay out the parts in sequence without separators.
    pub fn concat(&mut self, parts: impl IntoIterator<Item = Doc>) -> Doc {
        let mut parts = parts.into_iter();
        let Some(first) = parts.next() else {
            return self.text("");
        };
        let start = self.children.len();
        self.children.extend(parts);
        if self.children.len() == start {
            return first;
        }
        self.refer(first);
        for i in start..self.children.len() {
            self.refer(self.children[i]);
        }
        self.push(Node::Concat(first, start..self.children.len()))
    }

    /// Offer two legal spellings, preferring the first in a tie.
    pub fn choice(&mut self, preferred: Doc, other: Doc) -> Doc {
        self.refer(preferred);
        self.refer(other);
        self.push(Node::Choice(preferred, other))
    }

    /// Choose a layout within [`DEFAULT_BUDGET`] work units.
    /// Width counts Unicode scalar values. A layout can overflow if
    /// breaking the line would cost more overflow elsewhere.
    /// Returns `None` on budget exhaustion or excessive nesting.
    pub fn render(&self, root: Doc, width: usize) -> Option<String> {
        self.resolve(root, width, Strategy::Optimal, DEFAULT_BUDGET)
            .text
    }

    /// Resolve the whole document with an explicit search strategy and work budget.
    /// An incomplete search produces a report with no text.
    pub fn resolve(&self, root: Doc, width: usize, strategy: Strategy, budget: usize) -> Report {
        let mut search = Search {
            docs: self,
            width,
            strategy,
            budget,
            memo: BTreeMap::new(),
            results: Vec::new(),
            pending: Vec::new(),
            plans: Vec::new(),
            report: Report::default(),
        };
        search.report.text = search.print(root);
        search.report
    }
}

// Lexicographic cost. An overflowing column costs one, charged only when
// added. Starting farther left can never make the same suffix more costly.
#[derive(Clone, Copy)]
struct Candidate {
    overflow: usize,
    breaks: usize,
    column: usize,
    plan: usize,
}

enum Plan<'s> {
    Text(&'s str),
    Line(usize),
    Pair(usize, usize),
}

struct Search<'a, 's> {
    docs: &'a Docs<'s>,
    width: usize,
    strategy: Strategy,
    budget: usize,
    memo: BTreeMap<(usize, usize, usize), Range<usize>>,
    results: Vec<Candidate>,
    // Each unfinished combination owns a suffix until its candidates are pruned.
    pending: Vec<Candidate>,
    plans: Vec<Plan<'s>>,
    report: Report,
}

impl<'s> Search<'_, 's> {
    fn spend(&mut self, amount: usize) -> Option<()> {
        self.budget = self.budget.checked_sub(amount)?;
        self.report.work += amount;
        Some(())
    }

    fn plan(&mut self, plan: Plan<'s>) -> usize {
        self.plans.push(plan);
        self.plans.len() - 1
    }

    fn single(&mut self, candidate: Candidate) -> Range<usize> {
        let start = self.results.len();
        self.results.push(candidate);
        self.report.peak = self.report.peak.max(1);
        start..start + 1
    }

    fn prune(&mut self, from: usize) -> Range<usize> {
        let candidates = &mut self.pending[from..];
        // Stable sort preserves authored order for exact ties. A more costly
        // prefix is useful only if it leaves more room for a later suffix.
        candidates.sort_by_key(|c| (c.overflow, c.breaks, c.column));
        let start = self.results.len();
        let mut best = None;
        for &c in candidates.iter() {
            if best.is_none_or(|col| c.column < col) {
                self.results.push(c);
                best = Some(c.column);
                if self.strategy == Strategy::Local {
                    break;
                }
            }
        }
        self.pending.truncate(from);
        self.report.peak = self.report.peak.max(self.results.len() - start);
        start..self.results.len()
    }

    fn solve(&mut self, doc: Doc, col: usize, indent: usize, depth: usize) -> Option<Range<usize>> {
        self.spend(1)?;
        let key = (doc.0, col, indent);
        // Cache shared layouts, leaving single-use sequences and cheap
        // leaves out of the search table.
        let cache = self.docs.nodes[doc.0].references > 1
            && !matches!(self.docs.nodes[doc.0].node, Node::Line | Node::Text(_));
        if cache && let Some(range) = self.memo.get(&key) {
            self.report.hits += 1;
            return Some(range.clone());
        }
        // Bound the host stack independently of sequence length and width.
        if depth > 96 {
            return None;
        }
        let docs = self.docs;
        let result = match docs.nodes[doc.0].node.clone() {
            Node::Text(text) => {
                self.spend(text.len())?;
                let mut c = Candidate {
                    overflow: 0,
                    breaks: 0,
                    column: col,
                    plan: self.plan(Plan::Text(text)),
                };
                // Count Unicode scalar columns. Keep byte
                // offsets and the original spelling independent of width.
                for ch in text.chars() {
                    match ch {
                        '\r' => (),
                        '\n' => {
                            c.breaks += 1;
                            c.column = 0;
                        }
                        _ => {
                            c.column = c.column.checked_add(1)?;
                            c.overflow += usize::from(c.column > self.width);
                        }
                    }
                }
                self.single(c)
            }
            Node::Line => {
                self.spend(indent)?;
                let plan = self.plan(Plan::Line(indent));
                self.single(Candidate {
                    overflow: indent.saturating_sub(self.width),
                    breaks: 1,
                    column: indent,
                    plan,
                })
            }
            Node::Nest(spaces, body) => {
                self.solve(body, col, indent.checked_add(spaces)?, depth + 1)?
            }
            Node::Choice(a, b) => {
                let a = self.solve(a, col, indent, depth + 1)?;
                let b = self.solve(b, col, indent, depth + 1)?;
                self.spend(a.len() + b.len())?;
                let from = self.pending.len();
                self.pending.extend_from_slice(&self.results[a]);
                self.pending.extend_from_slice(&self.results[b]);
                self.prune(from)
            }
            Node::Concat(first, parts) => {
                let mut current = self.solve(first, col, indent, depth + 1)?;
                let from = self.pending.len();
                for &part in &docs.children[parts] {
                    for i in current {
                        let left = self.results[i];
                        let right = self.solve(part, left.column, indent, depth + 1)?;
                        self.spend(right.len())?;
                        for j in right {
                            let suffix = self.results[j];
                            let plan = self.plan(Plan::Pair(left.plan, suffix.plan));
                            self.pending.push(Candidate {
                                overflow: left.overflow.checked_add(suffix.overflow)?,
                                breaks: left.breaks.checked_add(suffix.breaks)?,
                                column: suffix.column,
                                plan,
                            });
                        }
                    }
                    current = self.prune(from);
                }
                current
            }
        };
        if cache {
            self.memo.insert(key, result.clone());
        }
        Some(result)
    }

    fn print(&mut self, root: Doc) -> Option<String> {
        let winner = self.solve(root, 0, 0, 0)?.start;
        let mut pending = vec![self.results[winner].plan];
        let mut output = String::new();
        while let Some(i) = pending.pop() {
            self.spend(1)?;
            match self.plans[i] {
                Plan::Text(text) => {
                    self.spend(text.len())?;
                    output.push_str(text);
                }
                Plan::Line(indent) => {
                    self.spend(indent)?;
                    output.push('\n');
                    output.extend(core::iter::repeat_n(' ', indent));
                }
                Plan::Pair(a, b) => pending.extend([b, a]),
            }
        }
        Some(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::borrow::ToOwned;

    #[test]
    fn a_suffix_can_change_the_best_call_layout() {
        let mut docs = Docs::default();
        let flat = docs.text("foo(a, b)");
        let broken = docs.text("foo(a,\n    b)");
        let call = docs.choice(flat, broken);
        let suffix = docs.text(" + c");
        let expr = docs.concat([call, suffix]);
        let local = docs.resolve(expr, 10, Strategy::Local, 200);
        assert_eq!(local.text.unwrap(), "foo(a, b) + c");
        let optimal = docs.resolve(expr, 10, Strategy::Optimal, 200);
        assert_eq!(optimal.text.unwrap(), "foo(a,\n    b) + c");
        assert_eq!(optimal.peak, 2);
        assert!(
            docs.resolve(expr, 10, Strategy::Optimal, optimal.work - 1)
                .text
                .is_none()
        );
        assert_eq!(docs.render(call, 10).unwrap(), "foo(a, b)");
    }

    #[test]
    fn compare_every_break_pattern_on_short_sequences() {
        let mut docs = Docs::default();
        let words = ["π", "abc", "defghij", "x", "yz", "a", "/*c*/"];
        let space = docs.text(" ");
        let line = docs.line();
        let gap = docs.choice(space, line);
        let mut parts = vec![docs.text(words[0])];
        for word in &words[1..] {
            parts.extend([gap, docs.text(word)]);
        }
        let seq = docs.concat(parts);
        let root = docs.nest(2, seq);
        for width in 0..=30 {
            let score = |text: &str| {
                let mut lines = text.split('\n');
                let end = lines.next_back().unwrap().chars().count();
                let overflow: usize = text
                    .split('\n')
                    .map(|l| l.chars().count().saturating_sub(width))
                    .sum();
                (overflow, lines.count(), end)
            };
            let expected = (0..1 << (words.len() - 1))
                .map(|mask| {
                    let mut s = words[0].to_owned();
                    for (i, word) in words[1..].iter().enumerate() {
                        s.push_str(if mask & (1 << i) == 0 { " " } else { "\n  " });
                        s.push_str(word);
                    }
                    score(&s)
                })
                .min()
                .unwrap();
            let actual = docs.render(root, width).unwrap();
            assert_eq!(score(&actual), expected, "width {width}: {actual:?}");
        }
    }

    #[test]
    fn identical_subproblems_share_work_but_indentation_matters() {
        let mut docs = Docs::default();
        let a = docs.text("α");
        let b = docs.text("β");
        let tie = docs.choice(a, b);
        let line = docs.line();
        let part = docs.concat([tie, line]);
        let repeated = docs.concat([part, part]);
        let indent = docs.nest(2, part);
        let verbatim = docs.text("/* comment */\r\n\t");
        let root = docs.concat([repeated, indent, verbatim]);
        let report = docs.resolve(root, 20, Strategy::Optimal, 200);
        assert!(report.hits > 0);
        assert_eq!(report.text.unwrap(), "α\nα\nα\n  /* comment */\r\n\t");
    }

    #[test]
    fn bound_depth_and_output_even_for_shared_documents() {
        let mut docs = Docs::default();
        let x = docs.text("x");
        let wide = docs.concat(core::iter::repeat_n(x, 10_000));
        assert_eq!(docs.render(wide, 20).unwrap().len(), 10_000);
        let mut deep = x;
        for _ in 0..10_000 {
            deep = docs.choice(deep, x);
        }
        assert!(docs.render(deep, 20).is_none());
        let mut repeated = docs.line();
        for _ in 0..30 {
            repeated = docs.concat([repeated, repeated]);
        }
        let limited = docs.resolve(repeated, 20, Strategy::Optimal, 500);
        assert!(limited.text.is_none());
        assert!(limited.work <= 500);
    }
}
