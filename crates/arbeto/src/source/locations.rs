//! Resolve source ranges on demand. Keep expression nodes free of location data.
use super::{
    SourceAuthoredRule, Span, split_rule_definition, split_top_level, split_transform_top_level,
    split_whitespace_top_level,
};

pub(super) fn fragment_span(source: &str, offset: usize, part: &str) -> Option<Span> {
    // Check the subslice by address. Text search would conflate repeated names.
    let start = (part.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
    let end = start.checked_add(part.len())?;
    source.get(start..end)?;
    Some(Span::new(
        offset.checked_add(start)?,
        offset.checked_add(end)?,
    ))
}

impl<'g> SourceAuthoredRule<'g> {
    // Keep the declaration and its leading trivia in one borrowed slice.
    fn spelling(&self) -> Option<(&'g str, &'g str)> {
        let source = self.source?;
        let length = self.source_span.end.checked_sub(self.source_span.start)?;
        source.split_at_checked(source.len().checked_sub(length)?)
    }

    /// Borrow the `///` lines preceding this declaration in source order.
    ///
    /// Each line loses its marker and one optional space. A bare `///`
    /// yields an empty line. Blank lines, ordinary comments, separators
    /// beginning with `////` and annotations can appear between lines.
    /// Synthesized and programmatic rules have no documentation. For an
    /// edited rule, use [`Grammar::declaration`](crate::Grammar::declaration)
    /// with the declaration ID of the edit or of a contributing alternative.
    pub fn documentation(&self) -> impl Iterator<Item = &'g str> + use<'g> {
        let (leading, _) = self.spelling().unwrap_or_default();
        leading.lines().filter_map(|line| {
            let body = line.trim_start().strip_prefix("///")?;
            (!body.starts_with('/')).then(|| body.strip_prefix(' ').unwrap_or(body))
        })
    }

    /// Byte range of a slice borrowed from this declaration, such as a rule
    /// name, binding or action argument. Equal text stored elsewhere returns
    /// `None`. For composed choices ask the original [declaration](crate::Grammar::declaration)
    /// for each branch. Programmatic rules have no spelling.
    #[must_use]
    pub fn fragment_span(&self, fragment: &str) -> Option<Span> {
        fragment_span(self.spelling()?.1, self.source_span.start, fragment)
    }

    fn parts(&self) -> Option<(&'g str, Option<&'g str>)> {
        let body = split_rule_definition(self.spelling()?.1.strip_prefix("rule ")?)?
            .2
            .trim();
        Some(match split_transform_top_level(body) {
            Some((input, output)) => (input, Some(output)),
            None => (body, None),
        })
    }

    fn terms_span(&self, input: &str) -> Option<Span> {
        let terms = split_whitespace_top_level(input);
        Some(
            self.fragment_span(terms.first()?)?
                .cover(self.fragment_span(terms.last()?)?),
        )
    }

    /// Range of the authored match expression, excluding a rule-wide action.
    /// Returns `None` for synthesized and programmatic rules.
    #[must_use]
    pub fn expression_span(&self) -> Option<Span> {
        self.terms_span(self.parts()?.0)
    }

    /// Range of the rule-wide output after `=>`, if present in source.
    #[must_use]
    pub fn action_span(&self) -> Option<Span> {
        self.fragment_span(self.parts()?.1?)
    }

    /// Range of a zero-based authored alternative, including its label.
    /// Use the original [alternative ID](crate::AlternativeId) after composition.
    #[must_use]
    pub fn alternative_span(&self, index: usize) -> Option<Span> {
        let (mut input, _) = self.parts()?;
        let count = self.expression.alternatives().len();
        if index >= count {
            return None;
        }
        loop {
            let choices = split_top_level(input, '|');
            if choices.len() == count {
                return self.terms_span(choices.get(index)?);
            }
            // A parenthesized choice can be the entire expression.
            let terms = split_whitespace_top_level(input);
            let [group] = terms.as_slice() else {
                return None;
            };
            let inner = group.strip_prefix('(')?.strip_suffix(')')?;
            input = split_transform_top_level(inner).map_or(inner, |(body, _)| body);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{DeclarationId, Grammar, Span, parse_grammar_source};

    #[test]
    fn documentation_preserves_spelling_and_stops_at_the_next_declaration() {
        let source = "/// Unicode λ\r\n  @first\r\n  ///\r\n // internal\r\n\r\n  //// line\r\n  ///   x\r\n  rule word = [a-z]+\r\nrule file = word";
        let grammar = Grammar::compile(source).unwrap();
        let word = grammar.rule("word").unwrap();
        assert!(word.documentation().eq(["Unicode λ", "", "  x"]));
        assert!(word.annotation("first").is_some());
        assert_eq!(
            word.fragment_span(word.documentation().next().unwrap()),
            None
        );
        let span = word.expression_span().unwrap();
        assert_eq!(&source[span.start..span.end], "[a-z]+");
        assert_eq!(grammar.rule("file").unwrap().documentation().next(), None);

        let parsed = parse_grammar_source("/// lost\nrule broken =\nrule ok = [x]");
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(parsed.rules[0].documentation().next(), None);
    }

    #[test]
    fn documentation_follows_authors_across_edits() {
        let base = "grammar base
            /// From base
            rule item = [a] #a
                /// Inside a rule
                | [b] #b
            rule file = item";
        let child = "grammar child extends base
            /// From child
            rule item += [c] #c";
        let grammar =
            Grammar::compose(parse_grammar_source(base), [parse_grammar_source(child)]).unwrap();
        assert_eq!(grammar.rule("file").unwrap().documentation().next(), None);
        let item = grammar.effective_rule("item").unwrap();
        assert_eq!(item.rule.documentation().next(), None);
        let docs = grammar.alternative_ids(item.id).map(|id| {
            grammar
                .declaration(id.declaration)
                .unwrap()
                .documentation()
                .next()
        });
        assert!(docs.eq([Some("From child"), Some("From base"), Some("From base")]));
    }

    #[test]
    fn spellings_are_local_to_the_declaration() {
        let src = "rule word = [a-z]+\r\nrule file =\r\n  // λ\r\n  word `|` #first\r\n  | word #second => build()";
        let grammar = Grammar::compile(src).unwrap();
        let rule = grammar.rule("file").unwrap();
        let text = |s: Option<Span>| {
            let s = s.unwrap();
            &src[s.start..s.end]
        };
        assert_eq!(text(rule.fragment_span(rule.name)), "file");
        assert_eq!(rule.fragment_span("file"), None);
        assert_eq!(
            text(rule.expression_span()),
            "word `|` #first\r\n  | word #second"
        );
        assert_eq!(text(rule.alternative_span(0)), "word `|` #first");
        assert_eq!(text(rule.alternative_span(1)), "word #second");
        assert_eq!(rule.alternative_span(2), None);
        assert_eq!(text(rule.action_span()), "build()");
        let analysis = grammar.analyze();
        let calls = analysis.calls(DeclarationId(1)).unwrap();
        assert_eq!(calls.len(), 2);
        for (call, (start, _)) in calls.iter().zip(src.match_indices("word").skip(1)) {
            assert_eq!(call.span, Some(Span::new(start, start + 4)));
        }
    }

    #[test]
    fn locate_branches_in_the_author_even_after_subtraction() {
        let inputs = [
            "grammar base\nrule a = ([a] #a | [b] #b)",
            "grammar more extends base\nrule a += [c] #c",
            "grammar less extends more\nrule a -= a",
        ];
        let layers = inputs.map(parse_grammar_source);
        let grammar = Grammar::resolve_target(&layers, "less").unwrap();
        assert_eq!(grammar.rule("a").unwrap().expression_span(), None);
        let branches = grammar.named_alternatives("a");
        assert_eq!(branches.len(), 2);
        for branch in branches {
            let id = branch.id;
            let author = grammar.declaration(id.declaration).unwrap();
            let span = author.alternative_span(id.index).unwrap();
            let (src, expected) = if branch.name == "b" {
                (inputs[0], "[b] #b")
            } else {
                (inputs[1], "[c] #c")
            };
            assert_eq!(&src[span.start..span.end], expected);
        }
    }

    #[test]
    fn invalid_fragments_have_their_own_spans() {
        for (src, bad) in [
            ("rule a = [a] #item | [b] #item", "item"),
            ("rule a = [a] => build(", "build("),
            ("rule a = [a] (name", "(name"),
        ] {
            let parsed = parse_grammar_source(src);
            assert_eq!(
                parsed.diagnostics[0].span(),
                Span::new(src.rfind(bad).unwrap(), src.len())
            );
        }
    }
}
