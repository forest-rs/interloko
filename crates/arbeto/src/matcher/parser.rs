//! Reuse match storage while keeping the result independent of the parser.

use super::{ParseContext, ParseStorage, SyntaxEvent, events, inspect_region_with};
use crate::{CompiledGrammar, ParseError, ParseMetrics, ParseReport};

/// A compiled grammar and scratch space for parsing independent source regions.
///
/// Create one with [`CompiledGrammar::parser`]. Each call starts with empty
/// memo tables and fresh metrics. The parser retains buffer capacity across
/// calls. Use [`Self::release_storage`] to give it back after a large input.
///
/// Results can borrow grammar data and source text. They remain valid across
/// subsequent calls, even when parsing different inputs or root rules.
///
/// ```
/// use arbeto::{CompiledGrammar, Span, parse_grammar_source};
///
/// let grammar = CompiledGrammar::compile(parse_grammar_source(
///     "rule name token = [a-z]+
///      rule number token = [0-9]+",
/// ));
/// let mut parser = grammar.parser();
/// let name = parser.parse("name", "one", 5).into_result().unwrap();
/// assert!(parser.parse("number", "?", 9).error.is_some());
/// let number = parser.parse("number", "1", 9).into_result().unwrap();
/// assert_eq!(name.root.span, Span::new(5, 8));
/// assert_eq!(number.root.span, Span::new(9, 10));
/// ```
pub struct Parser<'a, 'g> {
    grammar: &'a CompiledGrammar<'g>,
    storage: ParseStorage<'g>,
}

impl<'g> CompiledGrammar<'g> {
    /// Creates a parser that can reuse its buffers across calls.
    /// Buffers are allocated on demand. Independent parsers can share this grammar.
    #[must_use]
    pub const fn parser(&self) -> Parser<'_, 'g> {
        Parser {
            grammar: self,
            storage: ParseStorage::new(),
        }
    }
}

impl<'a, 'g> Parser<'a, 'g> {
    /// Returns the grammar used for matching and resolving action descriptors.
    #[must_use]
    pub const fn grammar(&self) -> &'a CompiledGrammar<'g> {
        self.grammar
    }

    /// Releases all retained match buffers. Already returned trees remain valid.
    pub fn release_storage(&mut self) {
        self.storage = ParseStorage::new();
    }

    fn start<'s>(&mut self, source: &'s str, offset: usize) -> ParseContext<'_, 'g, 's> {
        self.storage.start(source, offset, self.grammar.lookup())
    }

    /// Parses a region with the requested rule as the root. All spans include
    /// `source_offset`. The report can contain a matched prefix on failure.
    /// Use [`ParseReport::into_result`] to require a complete match.
    #[must_use]
    pub fn parse<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> ParseReport<'g, 's> {
        inspect_region_with(&mut self.start(source, source_offset), root_rule)
    }

    /// Parses an immutable, indexed [`SyntaxTree`](crate::SyntaxTree).
    ///
    /// Emitting the winning tree uses an explicit stack in parser storage.
    /// Nested grammar calls during matching can still use the host stack.
    ///
    /// To migrate a reader from `parse_lossless`, use `tree.root()`
    /// for the region, `cursor.children()` for its children and
    /// `cursor.element()` for text, spans and metadata. Check `tree.errors`
    /// before relying on a complete match. Both APIs preserve damaged input.
    ///
    /// ```
    /// use arbeto::{CompiledGrammar, Span, parse_grammar_source};
    ///
    /// let grammar = CompiledGrammar::compile(parse_grammar_source(
    ///     "rule name token = [a-z]+",
    /// ));
    /// let tree = grammar.parser().parse_syntax("name", "oak ", 5);
    /// assert!(tree.errors.is_empty());
    /// let name = tree.root().children().next().unwrap().element();
    /// assert_eq!(name.text, "oak");
    /// assert_eq!(name.span, Span::new(5, 8));
    /// let moved = tree.root_at(20).unwrap();
    /// assert_eq!(moved.element().span, Span::new(20, 24));
    /// ```
    #[must_use]
    pub fn parse_syntax<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> super::SyntaxTree<'g, 's> {
        super::syntax::parse(&mut self.start(source, source_offset), root_rule, None)
    }

    /// Parse a top-level `item*` or `item+`, resuming at the next consuming
    /// item after a failure. The named root spans the whole input. Each
    /// skipped run becomes a single error leaf and produces one diagnostic
    /// where matching stopped. A required first item is checked even at EOF.
    ///
    /// Other root shapes, including tokens, unapplied parameterized rules
    /// and whole-text exclusions, use [`Self::parse_syntax`].
    #[must_use]
    pub fn parse_repetition<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> super::SyntaxTree<'g, 's> {
        super::syntax::repetition(
            self.grammar,
            &mut self.start(source, source_offset),
            root_rule,
            || None,
        )
    }

    /// Retry only the runs skipped by [`Self::parse_repetition`] with an
    /// additional editing layer. The layer is built at most once, on failure.
    /// A rejected layer, partial match or match without an `@recover` fallback
    /// leaves the original skipped text and diagnostic intact.
    ///
    /// The returned tree retains original declaration IDs. Declarations from
    /// the temporary layer have no origin in the base grammar. Work counters
    /// include retries, while `memo_entries` counts only the primary parser.
    #[must_use]
    pub fn parse_repetition_with<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        layer: impl FnOnce() -> crate::ParsedGrammarSource<'g>,
    ) -> super::SyntaxTree<'g, 's> {
        super::syntax::repetition(
            self.grammar,
            &mut self.start(source, source_offset),
            root_rule,
            || Some(layer()),
        )
    }

    /// Parse with a grammar that explicitly marks fallback rules with
    /// `@recover=target`. Each winning fallback becomes one error leaf with
    /// its exact spelling and origin. Nested failures in that leaf are hidden.
    ///
    /// Diagnostics for the target rule precede any final region error.
    /// Unmarked rules behave as in [`Self::parse_syntax`]. Use a separate
    /// grammar without fallback rules for strict validation.
    #[must_use]
    pub fn parse_recovering<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
    ) -> super::SyntaxTree<'g, 's> {
        let grammar = self.grammar;
        super::syntax::parse(
            &mut self.start(source, source_offset),
            root_rule,
            Some(grammar),
        )
    }

    /// Visits a successful region without materializing a tree. No events
    /// are emitted on parse failure. See [`crate::visit_region_lossless`].
    pub fn visit_lossless<'s>(
        &mut self,
        root_rule: &'g str,
        source: &'s str,
        source_offset: usize,
        emit: impl FnMut(SyntaxEvent<'g, 's>),
    ) -> Result<ParseMetrics, ParseError<'g>> {
        events::visit(&mut self.start(source, source_offset), root_rule, emit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_grammar_source;

    #[test]
    fn releasing_capacity_preserves_results_and_allows_further_parses() {
        let grammar = CompiledGrammar::compile(parse_grammar_source("rule item = [a-z]+"));
        let mut parser = grammar.parser();
        let first = parser.parse_syntax("item", "first", 0);
        assert!(parser.storage.arena.nodes.capacity() > 0);
        assert!(parser.storage.memo.rules.entries.capacity() > 0);
        parser.release_storage();
        assert_eq!(parser.storage.arena.nodes.capacity(), 0);
        assert_eq!(parser.storage.memo.rules.entries.capacity(), 0);
        assert_eq!(parser.parse_syntax("item", "first", 0), first);
    }
}
