//! Evidence for the top-level branches of a single sample.

use super::{escape, track::Track};
use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
};
use arbeto::{AlternativeId, Grammar, ParseExplanation, Span, SyntaxEvent};
use core::fmt::Write as _;

/// Branch counts for a valid sample or the diagnostic path for an invalid one.
///
/// The trace borrows the grammar and keeps byte spans without borrowing
/// the sample text. Call [`Self::html`] to see the sample on the diagrams.
///
/// Counts describe the syntax Arbeto retains, including tokens and custom
/// trivia. A zero count can also mean that a rule was inlined, collapsed
/// or hidden inside a token. Lookahead and abandoned choices leave no hits.
#[derive(Debug)]
pub struct Trace<'a, 'g> {
    grammar: &'a Grammar<'g>,
    root: &'g str,
    branches: BTreeMap<AlternativeId, (usize, Span)>,
    failure: Option<ParseExplanation<'g>>,
}

impl<'a, 'g> Trace<'a, 'g> {
    /// Match a complete sample at an absolute byte offset. On failure,
    /// collect the path to the first expectation with [`arbeto::Parser::explain`].
    /// A rejected sample has no hits, even if a prefix matched.
    ///
    /// ```rust
    /// use arbeto::{Grammar, Span};
    /// use arbeto_railroad::Trace;
    ///
    /// let grammar = Grammar::compile("
    ///     rule file = item+
    ///     rule item = [a-z]+ #word | [0-9]+ #number
    /// ").unwrap();
    /// let number = grammar.named_alternatives("item")[1].id;
    /// let trace = Trace::parse(&grammar, "file", "abc 12 34", 0);
    /// assert_eq!(trace.hits(number), 2);
    /// assert_eq!(trace.first(number), Some(Span::new(4, 6)));
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `offset + source.len()` exceeds [`usize::MAX`].
    #[must_use]
    pub fn parse(grammar: &'a Grammar<'g>, root: &'g str, source: &str, offset: usize) -> Self {
        let mut parser = grammar.parser();
        let mut branches = BTreeMap::new();
        // A failed visit emits no events, even for an otherwise valid prefix.
        let result = parser.visit(root, source, offset, |event| {
            if let SyntaxEvent::Start(item) | SyntaxEvent::Token(item) = event
                && let Some(id) = item.origin
            {
                branches.entry(id).or_insert((0, item.span)).0 += 1;
            }
        });
        let failure = match result {
            Ok(_) => None,
            Err(_) => parser.explain(root, source, offset),
        };
        Self {
            grammar,
            root,
            branches,
            failure,
        }
    }

    /// Render linked diagrams with counts and first byte spans on each
    /// retained branch, or the path to the first expectation on failure.
    #[must_use]
    pub fn html(&self) -> String {
        super::atlas(self.grammar, Some(self))
    }

    pub(super) fn summary(&self, out: &mut String) {
        let root = escape(self.root);
        if let Some(report) = self.failure() {
            write!(
                out,
                r#"<aside class="error"><b>{root}</b> · {}"#,
                escape(&report.error.to_string())
            )
            .unwrap();
            for (i, frame) in report.context.iter().enumerate() {
                out.push_str(if i == 0 { "<br>" } else { " → " });
                let name = escape(frame.rule);
                if self
                    .grammar
                    .effective_rule(frame.rule)
                    .is_some_and(|r| r.declaration_id == frame.declaration)
                {
                    write!(out, r##"<a href="#rule-{name}">{name}</a>"##).unwrap();
                } else {
                    out.push_str(&name);
                }
            }
            out.push_str("</aside>");
        } else {
            write!(out, r##"<aside><a href="#rule-{root}">{root}</a> · Sample accepted<br>Counts and first byte ranges refer to retained syntax. Inline or collapsed rules may have no count.</aside>"##).unwrap();
        }
    }

    pub(super) fn mark(&self, track: Track, id: AlternativeId) -> Track {
        if let Some(span) = self.first(id) {
            track.annotation(
                "hit",
                &format!("{}× · first {}..{}", self.hits(id), span.start, span.end),
            )
        } else if self.on_path(id) {
            track.annotation("failure", "diagnostic path")
        } else {
            track
        }
    }

    /// Number of retained occurrences of this authored branch.
    /// Use [`Grammar::alternative_ids`] for the effective display order.
    #[must_use]
    pub fn hits(&self, id: AlternativeId) -> usize {
        self.branches.get(&id).map_or(0, |&(count, _)| count)
    }

    /// Absolute byte span of the first occurrence in syntax preorder.
    #[must_use]
    pub fn first(&self, id: AlternativeId) -> Option<Span> {
        self.branches.get(&id).map(|&(_, span)| span)
    }

    /// The strict diagnostic and its enclosing rules, or `None` on success.
    #[must_use]
    pub fn failure(&self) -> Option<&ParseExplanation<'g>> {
        self.failure.as_ref()
    }

    /// Whether a diagnostic frame identifies this branch. When a frame has
    /// no known origin, only the enclosing rule is known.
    #[must_use]
    pub fn on_path(&self, id: AlternativeId) -> bool {
        self.failure()
            .is_some_and(|report| report.context.iter().any(|frame| frame.origin == Some(id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arbeto::parse_grammar_source as source;

    #[test]
    fn inherited_branches_keep_their_author_on_both_paths() {
        let grammar = Grammar::compose(
            source(
                "grammar base
                rule item = `v` number #vector | `p` number #point
                rule number token = [0-9]+",
            ),
            [source(
                "grammar child extends base
                rule item += `f` number #flag
                rule file = item+",
            )],
        )
        .unwrap();
        let [flag, vector, point]: [_; 3] = grammar.named_alternatives("item").try_into().unwrap();
        assert_ne!(flag.id.declaration, vector.id.declaration);
        assert_eq!(flag.id.index, vector.id.index);

        let trace = Trace::parse(&grammar, "file", "v 1 f 2 v 3", 20);
        assert!(trace.failure().is_none());
        assert_eq!(trace.hits(vector.id), 2);
        assert_eq!(trace.first(vector.id), Some(Span::new(20, 23)));
        assert_eq!(trace.hits(flag.id), 1);
        assert_eq!(trace.hits(point.id), 0);
        let page = trace.html();
        assert!(page.contains("2× · first 20..23"));
        assert!(page.contains("1× · first 24..27"));

        let trace = Trace::parse(&grammar, "item", "v ?", 20);
        let report = trace.failure().unwrap();
        assert_eq!(report.error.span, Span::new(22, 23));
        assert_eq!(report.context[0].declaration, flag.id.declaration);
        assert!(trace.on_path(vector.id));
        assert!(!trace.on_path(flag.id));
        let page = trace.html();
        assert!(page.contains("diagnostic path"));
        assert!(page.contains("parse error at 22..23"));
        assert!(!page.contains("× · first"));
        assert_eq!(trace.hits(vector.id), 0);
    }

    #[test]
    fn only_retained_syntax_counts() {
        let grammar = Grammar::compile(
            "rule file = word `!` | &word plain
             rule plain inline = word
             rule word token = [a-z]+",
        )
        .unwrap();
        let ids = |name| grammar.alternative_ids(grammar.effective_rule(name).unwrap().id);
        let mut choices = ids("file");
        let trace = Trace::parse(&grammar, "file", "hello", 0);
        assert_eq!(trace.hits(choices.next().unwrap()), 0);
        assert_eq!(trace.hits(choices.next().unwrap()), 1);
        assert_eq!(trace.hits(ids("plain").next().unwrap()), 0);
        let word = ids("word").next().unwrap();
        assert_eq!(trace.hits(word), 1);

        let trace = Trace::parse(&grammar, "file", "hello ?", 0);
        assert!(trace.failure().is_some());
        assert_eq!(trace.first(word), None);
    }
}
