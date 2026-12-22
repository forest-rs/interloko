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
    /// Byte range of a slice borrowed from this declaration, such as a rule
    /// name, binding or action argument. Equal text stored elsewhere returns
    /// `None`. For composed choices ask the original [declaration](crate::Grammar::declaration)
    /// for each branch. Programmatic rules have no spelling.
    #[must_use]
    pub fn fragment_span(&self, fragment: &str) -> Option<Span> {
        fragment_span(self.source?, self.source_span.start, fragment)
    }

    fn parts(&self) -> Option<(&'g str, Option<&'g str>)> {
        let body = split_rule_definition(self.source?.strip_prefix("rule ")?)?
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
