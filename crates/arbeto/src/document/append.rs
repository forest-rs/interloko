use super::{Parser, Region, Span, SubtreeWork};
use crate::{DeclarationId, SyntaxKind};

/// An input that grows by UTF-8 chunks, such as a journal or a REPL buffer.
///
/// Pick a retained rule like `statement` as the unit of reuse. As with
/// [`Document::with_subtrees`](crate::Document::with_subtrees), matching starts
/// at the root on each append. The matcher copies indexed subtrees instead of
/// running their bodies again when their reads are still valid. It revisits
/// calls that depended on the old end of input. Building each snapshot still
/// takes space and time proportional to the retained syntax.
///
/// ```
/// use arbeto::{AppendSession, Grammar, Span};
///
/// let grammar = Grammar::compile("
///     rule journal = entry*
///     rule entry = [a-z]+ `;`
/// ")?;
/// let mut input = AppendSession::new(grammar.parser(), "journal", "entry").unwrap();
/// assert_eq!(input.append("oak;").pending, None);
/// let change = input.append("ce");
/// assert_eq!(change.reused_subtrees, 1);
/// assert_eq!(change.pending, Some(Span::new(4, 6)));
/// assert_eq!(input.append("dar;").pending, None);
/// let journal = input.finish();
/// assert_eq!(journal.root().text(), "oak;cedar;");
/// assert!(journal.errors.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct AppendSession<'a, 'g> {
    parser: Parser<'a, 'g>,
    root: &'g str,
    item: DeclarationId,
    scratch: SubtreeWork<'g>,
    region: Region<'g>,
}

/// Results of appending one chunk. All ranges use bytes from the start of the stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AppendChange {
    /// Bytes added by this call.
    pub appended: Span,
    /// Unmatched suffix, including an empty range for a missing required item.
    /// `None` means the current input parses completely. More input may change
    /// either outcome, and a malformed suffix may never become valid.
    pub pending: Option<Span>,
    /// Number of calls whose bodies were skipped by reusing retained syntax.
    pub reused_subtrees: usize,
    /// Number of syntax elements in those subtrees.
    pub reused_nodes: usize,
}

impl<'a, 'g> AppendSession<'a, 'g> {
    /// Start with empty input. Returns `None` if either rule is unknown or
    /// requires arguments. Start a new session to change the grammar or root.
    #[must_use]
    pub fn new(mut parser: Parser<'a, 'g>, root: &str, item: &str) -> Option<Self> {
        let grammar = parser.grammar();
        let root = grammar.effective_rule(root)?.rule;
        let item = grammar.effective_rule(item)?;
        if !root.params.is_empty() || !item.rule.params.is_empty() {
            return None;
        }
        let root = root.name;
        let item = item.declaration_id;
        let region = Region::from_parse(parser.inspect(root, "", 0), Default::default());
        Some(Self {
            parser,
            root,
            item,
            scratch: SubtreeWork::default(),
            region,
        })
    }

    /// Extend the input. The session retains its own copy of the new bytes.
    pub fn append(&mut self, chunk: &str) -> AppendChange {
        let region = &mut self.region;
        let start = region.root().text().len();
        (region.errors, region.metrics, region.recovery) = self.scratch.append(
            &mut self.parser,
            self.root,
            self.item,
            &mut region.tree,
            &mut region.index,
            chunk,
        );
        let pending = region
            .root()
            .children()
            .find(|child| child.element().kind == SyntaxKind::RecoveryError)
            .map(|child| child.span());
        AppendChange {
            appended: Span::new(start, start + chunk.len()),
            pending,
            reused_subtrees: self.scratch.reused,
            reused_nodes: self.scratch.nodes,
        }
    }

    /// Inspect the current snapshot. Diagnostics and unmatched bytes are
    /// provisional until [`Self::finish`].
    #[must_use]
    pub fn current(&self) -> &Region<'g> {
        &self.region
    }

    /// Accept EOF and keep the tree and final diagnostics without reparsing.
    /// The result only borrows names and literals from the grammar source.
    #[must_use]
    pub fn finish(mut self) -> Region<'g> {
        self.region.index = Default::default();
        self.region
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Grammar;
    use alloc::format;

    const JOURNAL: &str = "
        rule journal = item*
        rule item = list<sum> `;`
        rule list<t> = t (`,` t)*
        rule sum = sum `+` number | number
        rule number = [0-9]+";

    #[test]
    fn resume_across_recursive_and_parametric_items() {
        let prefix = "1+2,3;".repeat(128);
        let result = {
            let grammar = Grammar::compile(JOURNAL).unwrap();
            let mut input = AppendSession::new(
                grammar.parser(),
                &alloc::string::String::from("journal"),
                "item",
            )
            .unwrap();
            assert_eq!(input.append(&prefix).pending, None);
            let first = input.current().metrics.rule_attempts;
            let change = input.append("4;");
            assert_eq!(change.reused_subtrees, 128);
            assert!(change.reused_nodes > 128);
            assert!(input.current().metrics.rule_attempts < first);
            let change = input.append("5+");
            assert_eq!(change.reused_subtrees, 129);
            assert_eq!(change.pending, Some(change.appended));
            let change = input.append("6;");
            assert_eq!(change.reused_subtrees, 129);
            assert_eq!(change.pending, None);
            input.finish()
        };
        let source = format!("{prefix}4;5+6;");
        let grammar = Grammar::compile(JOURNAL).unwrap();
        let fresh = grammar.parser().parse("journal", &source, 0).unwrap();
        assert_eq!(result.root(), fresh.root());
        assert_eq!(result.errors, fresh.errors);
    }

    #[test]
    fn old_eof_is_a_dependency_even_when_the_item_matched() {
        let grammar = Grammar::compile(
            "
            rule journal = item*
            rule item = `!` !`?` #short | `!?` #long
        ",
        )
        .unwrap();
        let mut input = AppendSession::new(grammar.parser(), "journal", "item").unwrap();
        input.append("!!");
        let change = input.append("?");
        assert_eq!(change.reused_subtrees, 1);
        assert_eq!(change.pending, None);
        let fresh = grammar.parser().parse("journal", "!!?", 0).unwrap();
        assert_eq!(input.finish().root(), fresh.root());
    }

    #[test]
    fn all_chunk_boundaries_agree_with_inspection_including_old_eof_probes() {
        let grammar = Grammar::compile(
            "
            rule journal = item+
            rule item = [a] [β] #long | [a] #short
        ",
        )
        .unwrap();
        for source in ["", "aβ a", "aβaβ?", " ?", "a β a   "] {
            for split in (0..=source.len()).filter(|&i| source.is_char_boundary(i)) {
                let mut input = AppendSession::new(grammar.parser(), "journal", "item").unwrap();
                for part in [&source[..split], &source[split..]] {
                    let change = input.append(part);
                    let fresh =
                        grammar
                            .parser()
                            .inspect("journal", &source[..change.appended.end], 0);
                    assert_eq!(change.pending.is_none(), fresh.errors.is_empty());
                    assert_eq!(input.current().root(), fresh.root());
                    assert_eq!(input.current().errors, fresh.errors);
                }
                assert_eq!(input.finish().root().text(), source);
            }
        }
    }
}
