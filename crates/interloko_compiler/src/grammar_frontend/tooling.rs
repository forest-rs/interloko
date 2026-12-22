//! Source tools for the built-in Interloko environments, enabled by `tooling`.
//! Use the same grammar selection as the compiler. No lowering or execution
//! is required. Offsets always refer to the original UTF-8 file.
//! Staged blocks must occur between independently parseable definitions.
//!
//! ```
//! use interloko_compiler::grammar_frontend::{GrammarEnvironmentSelection, tooling::SourceTools};
//!
//! let tools = SourceTools::new(&GrammarEnvironmentSelection::base_loko()).unwrap();
//! let source = "define function main() 40+2 end;";
//! let batch = tools.format(source, 80).unwrap();
//! assert_eq!(batch.apply(), "define function main()\n  40 + 2\nend;");
//! let scopes = tools.highlight(source).unwrap();
//! assert!(scopes.iter().any(|h| h.scope == "value.declaration"));
//! ```

mod layout;

use alloc::{string::String, vec::Vec};
pub use arbeto::format::{Affinity, FormatEdits};
use arbeto::{Grammar, Selectors, SyntaxElement, SyntaxKind, highlight};

use super::{
    CALCULATOR_GRAMMAR_SLUG, GrammarEnvironmentSelection, GrammarFrontendRegistry,
    RECORDS_GRAMMAR_SLUG, calculator, compile_grammar_for_environment, discover_staged_regions,
    grammar, records,
};
use crate::syntax::Span;

/// A non-overlapping, syntax-derived scope for an editor or renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Highlight {
    /// Original half-open byte range.
    pub span: Span,
    /// Dot-separated role, such as `function.call`.
    pub scope: &'static str,
}

/// Why a file could not be processed. Failed formatting returns no edits.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The selected environment is outside the built-in registry.
    Environment(String),
    /// A staged grammar directive is invalid or missing.
    Directive(Span),
    /// The source contains a syntax error.
    Syntax(Span),
    /// The selection is reversed or splits a UTF-8 character.
    InvalidSelection,
    /// A proposed edit failed a structural or stability check.
    Format(arbeto::format::Error),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Environment(name) => write!(f, "unsupported grammar {name}"),
            Self::Directive(span) => {
                write!(f, "invalid staged grammar directive at byte {}", span.start)
            }
            Self::Syntax(span) => write!(f, "syntax error at byte {}", span.start),
            Self::InvalidSelection => f.write_str("selection must be a valid UTF-8 byte range"),
            Self::Format(error) => error.fmt(f),
        }
    }
}

impl core::error::Error for Error {}

struct Language {
    grammar: Grammar<'static>,
    rule: &'static str,
    scopes: Selectors<'static>,
    roles: Selectors<'static>,
}

impl Language {
    fn inspect<'s>(&self, text: &'s str, offset: usize) -> arbeto::Parse<'static, 's> {
        let mut parser = self.grammar.parser();
        if self.rule == "source-file" {
            parser.parse_repetition_with(self.rule, text, offset, || {
                arbeto::parse_grammar_source(include_str!("../../grammars/recover_loko.arbeto"))
            })
        } else {
            parser.parse_repetition(self.rule, text, offset)
        }
    }

    fn new(grammar: Grammar<'static>, rule: &'static str) -> Self {
        let scopes = Selectors::highlights(
            &grammar,
            &[
                ("base-loko", include_str!("../../grammars/highlight.arbeto")),
                (
                    "calculator",
                    "name @identifier
                     number @number
                     float @number
                     add-op @operator
                     mul-op @operator",
                ),
                (
                    "records",
                    "record-name @type.declaration
                     type-name @type
                     field-name @property.declaration",
                ),
            ],
        )
        .expect("built-in highlight selectors")
        .with_fallback(terminal);
        let roles = layout::roles(&grammar);
        Self {
            grammar,
            rule,
            scopes,
            roles,
        }
    }
}

// Match terminals, never arbitrary text that resembles a keyword inside
// a name, string, symbol or comment.
fn terminal(e: SyntaxElement<'_, '_>) -> Option<&'static str> {
    match e.kind {
        SyntaxKind::Trivia { .. } if e.alternative_name == Some("comment") => Some("comment"),
        SyntaxKind::Literal {
            value:
                "define" | "function" | "method" | "generic" | "class" | "constant" | "slot" | "let"
                | "local" | "record",
        } => Some("keyword.declaration"),
        SyntaxKind::Literal {
            value:
                "if" | "else" | "elseif" | "unless" | "select" | "match" | "case" | "otherwise" | "for"
                | "while" | "until" | "handle" | "with" | "when" | "restart" | "block" | "begin"
                | "cleanup" | "exception" | "end",
        } => Some("keyword.control"),
        SyntaxKind::Literal {
            value: "=" | ":=" | "::" | "=>" | "^" | "-" | "~",
        } => Some("operator"),
        _ => None,
    }
}

/// Reusable grammar and selectors for one built-in environment.
pub struct SourceTools {
    host: Language,
    staged: bool,
}

impl SourceTools {
    /// Compile the selected environment once, including its dialect overrides.
    pub fn new(environment: &GrammarEnvironmentSelection) -> Result<Self, Error> {
        let slug = environment.as_str();
        let provider = GrammarFrontendRegistry::builtin()
            .environment_provider(slug)
            .ok_or_else(|| Error::Environment(slug.into()))?;
        Ok(Self {
            host: Language::new(compile_grammar_for_environment(slug), "source-file"),
            staged: provider.discovers_staged_regions(),
        })
    }

    /// Highlight in file order. Keep intact definitions around damaged syntax.
    pub fn highlight(&self, source: &str) -> Result<Vec<Highlight>, Error> {
        let mut spans = Vec::new();
        self.regions(source, |language, text, offset| {
            let tree = language.inspect(text, offset);
            highlight::visit_tree(tree.root(), &language.scopes, |e, scope| {
                spans.push(Highlight {
                    span: e.span.into(),
                    scope,
                });
            });
            Ok(())
        })?;
        Ok(spans)
    }

    /// Produce checked whitespace edits for an intact file. Apply the batch
    /// with [`FormatEdits::apply`] or use its cursor mapping in an editor.
    /// Each definition gets an independent layout budget. The width is in
    /// Unicode scalar values. Top-level gaps and directives stay verbatim.
    pub fn format<'s>(&self, source: &'s str, width: usize) -> Result<FormatEdits<'s>, Error> {
        self.edits(source, width, None)
    }

    /// Format intact definitions intersecting a UTF-8 byte range, leaving
    /// damaged and unselected code untouched. An empty range selects the
    /// definition containing the caret. A gap selects nothing.
    pub fn format_range<'s>(
        &self,
        source: &'s str,
        width: usize,
        selection: Span,
    ) -> Result<FormatEdits<'s>, Error> {
        if source.get(selection.start..selection.end).is_none() {
            return Err(Error::InvalidSelection);
        }
        self.edits(source, width, Some(selection))
    }

    fn edits<'s>(
        &self,
        source: &'s str,
        width: usize,
        selection: Option<Span>,
    ) -> Result<FormatEdits<'s>, Error> {
        let mut edits = FormatEdits::new(source);
        let crlf = source.contains("\r\n");
        self.regions(source, |language, text, offset| {
            let mut parser = language.grammar.parser();
            let parsed = if selection.is_some() {
                language.inspect(text, offset)
            } else {
                parser
                    .parse(language.rule, text, offset)
                    .map_err(|e| Error::Syntax(e.span.into()))?
            };
            let Some(root) = parsed.matched() else {
                return Ok(());
            };
            for item in root.named_children() {
                if let Some(range) = selection {
                    let span = item.span();
                    if !span.contains_offset(range.start)
                        && !(range.start < span.start && span.start < range.end)
                    {
                        continue;
                    }
                    if item
                        .walk()
                        .any(|n| n.element().kind.role() == arbeto::SyntaxRole::RecoveryError)
                    {
                        continue;
                    }
                }
                edits
                    .format_node(&mut parser, item, width, |node| {
                        layout::document(node, &language.roles, crlf)
                    })
                    .map_err(Error::Format)?;
            }
            Ok(())
        })?;
        Ok(edits)
    }

    // Use the compiler's activation and delimiter rules. Only independently
    // parseable regions may be rewritten. Keep directives in the host gaps.
    fn regions(
        &self,
        source: &str,
        mut visit: impl FnMut(&Language, &str, usize) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut start = 0;
        if self.staged {
            let discovery = discover_staged_regions(source, &GrammarFrontendRegistry::builtin());
            if let Some(diagnostic) = discovery.diagnostics.first() {
                return Err(Error::Directive(diagnostic.span));
            }
            let (mut calculator, mut records) = (None, None);
            for region in discovery.regions {
                visit(&self.host, &source[start..region.body_span.start], start)?;
                let (cache, grammar) = match region.adapter.grammar_slug() {
                    CALCULATOR_GRAMMAR_SLUG => {
                        (&mut calculator, calculator::CALCULATOR_GRAMMAR_SOURCE)
                    }
                    RECORDS_GRAMMAR_SLUG => (&mut records, records::RECORDS_GRAMMAR_SOURCE),
                    slug => return Err(Error::Environment(slug.into())),
                };
                let language = cache.get_or_insert_with(|| {
                    Language::new(
                        grammar::parse_source_authored_grammar(grammar),
                        region.adapter.root_rule(),
                    )
                });
                visit(language, region.body, region.body_span.start)?;
                start = region.body_span.end;
            }
        }
        visit(&self.host, &source[start..], start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> SourceTools {
        SourceTools::new(&GrammarEnvironmentSelection::base_loko()).unwrap()
    }

    #[test]
    fn caret_formats_one_definition_through_damage_and_maps_the_name() {
        let tools = base();
        let source = "// π\r\ndefine function bad() let = 3; end;\r\ndefine function main() let n=40; n+2 end;\r\ndefine function last() 1+2 end;";
        let highlights = tools.highlight(source).unwrap();
        let name = source.find("n+2").unwrap();
        assert!(highlights.iter().any(|h| h.scope == "error"));
        assert!(
            highlights
                .iter()
                .any(|h| h.scope == "variable" && h.span.start == name)
        );
        assert!(matches!(tools.format(source, 80), Err(Error::Syntax(_))));
        let batch = tools
            .format_range(source, 80, Span::new(name, name))
            .unwrap();
        let after = batch.apply();
        assert_eq!(
            after,
            source.replace(
                "() let n=40; n+2 end",
                "()\r\n  let n = 40;\r\n  n + 2\r\nend"
            )
        );
        assert_eq!(batch.map_cursor(name, Affinity::After), after.find("n + 2"));
        assert!(matches!(
            tools.format_range(source, 80, Span::new(4, 4)),
            Err(Error::InvalidSelection)
        ));
        assert_eq!(
            tools
                .format_range(source, 80, Span::new(0, 0))
                .unwrap()
                .edits()
                .len(),
            0
        );
    }

    #[test]
    fn width_wraps_arguments_and_preserves_comments_strings_and_unary_signs() {
        let source = "define function main() let foo=2; first(second(1,2),foo,3) end;\n\
                      // keep π\ndefine function msg() \"1+2, 3\" end;\n\
                      define function neg(x) -x+1 end;";
        let tools = base();
        let narrow = tools.format(source, 24).unwrap().apply();
        assert!(narrow.contains("first(second(1, 2),\n    foo, 3)"));
        assert!(narrow.contains("// keep π\ndefine function msg()\n  \"1+2, 3\""));
        assert!(narrow.contains("-x + 1"));
        assert_eq!(tools.format(&narrow, 24).unwrap().edits().len(), 0);
        assert!(
            tools
                .format(source, 80)
                .unwrap()
                .apply()
                .contains("first(second(1, 2), foo, 3)")
        );
    }

    #[test]
    fn staged_scopes_and_edits_use_absolute_coordinates() {
        let source = "// grammar-activate: calculator\n\
                      // staged-loko: calculator\nhelper=40 // π\n// end-staged-loko\n\
                      // grammar-activate: records\n\
                      // staged-loko: records\nrecord circle radius:<integer> end\n// end-staged-loko\n\
                      define function main() helper()+2 end;";
        let tools = base();
        let old = tools.highlight(source).unwrap();
        let batch = tools.format(source, 80).unwrap();
        let after = batch.apply();
        assert!(after.contains("helper = 40 // π"));
        assert!(after.contains("record circle\n  radius: <integer>\nend"));
        assert!(after.ends_with("main()\n  helper() + 2\nend;"));
        let new = tools.highlight(&after).unwrap();
        assert_eq!(new.len(), old.len());
        for (a, b) in old.iter().zip(&new) {
            assert_eq!(a.scope, b.scope);
            assert_eq!(
                batch.map_cursor(a.span.start, Affinity::After),
                Some(b.span.start)
            );
            assert_eq!(
                batch.map_cursor(a.span.end, Affinity::Before),
                Some(b.span.end)
            );
        }
        assert!(matches!(
            tools.highlight("// staged-loko: records\n"),
            Err(Error::Directive(_))
        ));
    }

    #[test]
    fn roles_follow_the_composed_dialect_and_the_last_arm_owns_its_break_once() {
        let tools = SourceTools::new(&GrammarEnvironmentSelection::derived_host()).unwrap();
        let source = include_str!("../../../../corpus/pass/mop/composed_dialect.loko");
        assert!(
            tools
                .highlight(source)
                .unwrap()
                .iter()
                .any(|h| h.scope == "keyword.control"
                    && &source[h.span.start..h.span.end] == "match")
        );
        assert_eq!(tools.format(source, 80).unwrap().apply(), source);
        let case = include_str!("../../../../corpus/pass/control_flow/case_without_otherwise.loko");
        let after = base().format(case, 80).unwrap().apply();
        assert!(after.contains("c.count + 10\n  end"));
        assert!(after.contains("slot count :: <integer>"));
    }
}
