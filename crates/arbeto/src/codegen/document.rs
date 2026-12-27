//! Generate both parser paths from the same grammar declarations.

use super::{GenerateError, parser};
use crate::{Grammar, parse_grammar_source};
use alloc::string::{String, ToString};
use core::fmt::Write;

/// Generate a parser and a `Language` that opens incremental documents.
///
/// Pass the base grammar and its layers, from weakest to strongest. The
/// generated module embeds those same sources for diagnostics, selectors
/// and formatting. `Language::new()` compiles them once, and
/// `language.document()` opens a fresh [`Document`](crate::Document) for
/// the specified root. Each region needs to be independent.
///
/// Successful regions use generated code. On an ordinary mismatch the
/// runtime parser inspects that region for diagnostics. A work limit,
/// nesting limit or recursive cycle rejects the entire update.
/// [`Document::replace_region`](crate::Document::replace_region) can reuse
/// the region's text and tree buffers after a successful match. Like
/// [`Document::new`](crate::Document::new),
/// this operates on complete regions without recovery annotations or subtree reuse.
pub fn document(base: &str, layers: &[&str], root: &str) -> Result<String, GenerateError> {
    let mut grammar = Grammar::compile(base).map_err(|e| GenerateError::Grammar(e.to_string()))?;
    for layer in layers {
        grammar
            .push_layer(parse_grammar_source(layer))
            .map_err(|e| GenerateError::Grammar(e.to_string()))?;
    }
    let mut output = parser(&grammar, root)?;
    writeln!(
        output,
        r#"
/// One grammar shared by documents, diagnostics and selectors.
pub struct Language(::arbeto::Grammar<'static>);

#[allow(dead_code, reason = "consumers choose which document operations to use")]
impl Language {{
    /// Compile the same declarations used to generate the parser.
    pub fn new() -> Result<Self, ::arbeto::GrammarError<'static>> {{
        let layers: &[&'static str] = &{layers:?};
        let mut grammar = ::arbeto::Grammar::compile({base:?})?;
        for layer in layers {{
            grammar.push_layer(::arbeto::parse_grammar_source(layer))?;
        }}
        Ok(Self(grammar))
    }}

    /// Compile selectors and resolve actions against this grammar.
    pub fn grammar(&self) -> &::arbeto::Grammar<'static> {{ &self.0 }}

    /// Open an empty document with the generated entry rule.
    pub fn document(&self) -> ::arbeto::Document<'_, 'static> {{
        self.document_with_limits(::arbeto::ParseLimits::default())
    }}

    /// Set independent recognition limits for each changed region.
    /// Ordinary mismatches may also require runtime diagnostic work.
    pub fn document_with_limits(&self, limits: ::arbeto::ParseLimits) -> ::arbeto::Document<'_, 'static> {{
        ::arbeto::__generated::document(&self.0, {root:?}, Regions(Parser::default(), limits))
    }}
}}

struct Regions(Parser, ::arbeto::ParseLimits);

impl ::arbeto::__generated::RegionParser for Regions {{
    fn region<'s>(&mut self, source: &'s str, offset: usize)
        -> Result<::arbeto::Parse<'static, 's>, ReduceError<::core::convert::Infallible>>
    {{
        self.0.parse_with_limits(source, offset, self.1)
    }}

    fn replace(&mut self, source: &str, offset: usize,
        store: &mut dyn FnMut(&::arbeto::Parse<'static, '_>))
        -> Result<(), ReduceError<::core::convert::Infallible>>
    {{
        self.0.parse_scoped_with_limits(source, offset, self.1, store)
    }}

    fn release(&mut self) {{ self.0 = Parser::default(); }}
}}"#
    )
    .unwrap();
    Ok(output)
}
