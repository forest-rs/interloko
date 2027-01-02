//! Generate both parser paths from the same grammar declarations.

use super::{GenerateError, generate};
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
/// Use [`document_roots`] to share one module across several entry rules.
///
/// Successful regions use generated code. On an ordinary mismatch the
/// runtime parser inspects that region for diagnostics. A work limit,
/// nesting limit or recursive cycle rejects the entire update.
/// [`Document::replace_region`](crate::Document::replace_region) can reuse
/// the region's text and tree buffers after a successful match. Like
/// [`Document::new`](crate::Document::new),
/// this operates on complete regions without subtree reuse. To retain good
/// syntax inside a damaged region, call `language.recovering_document`
/// with a separate editing rule, generated limits and a per-region recovery
/// allowance. Keep the fallback rules out of the strict root.
pub fn document(base: &str, layers: &[&str], root: &str) -> Result<String, GenerateError> {
    emit(base, layers, &[root], false)
}

/// Generate one [`Language`](document()) for several document entry rules.
///
/// `language.document(Root::Record)` fixes an entry for the lifetime of
/// that document. Another document can use `Root::Property` without
/// compiling the grammar again. Pass the root first to
/// `language.document_with_limits(root, limits)` too. The generated
/// [parser](super::parser_roots) can still parse any of the entries directly.
///
/// A single document has one framing contract. For heterogeneous records
/// in the same sequence, use a choice such as `rule record = header | data`.
///
/// ```rust
/// let grammar = "
///     rule record = name `{` property* `}`
///     rule property = name `=` name `;`
///     rule name lexical token = [a-z]+
/// ";
/// let module = arbeto::codegen::document_roots(grammar, &[], &["record", "property"])?;
/// # Ok::<(), arbeto::codegen::GenerateError>(())
/// ```
pub fn document_roots(
    base: &str,
    layers: &[&str],
    roots: &[&str],
) -> Result<String, GenerateError> {
    emit(base, layers, roots, true)
}

fn emit(
    base: &str,
    layers: &[&str],
    roots: &[&str],
    multiple: bool,
) -> Result<String, GenerateError> {
    let mut grammar = Grammar::compile(base).map_err(|e| GenerateError::Grammar(e.to_string()))?;
    for layer in layers {
        grammar
            .push_layer(parse_grammar_source(layer))
            .map_err(|e| GenerateError::Grammar(e.to_string()))?;
    }
    let interface = if multiple {
        super::Interface::Roots
    } else {
        super::Interface::Single
    };
    let mut output = generate(&grammar, roots, interface, |_| true)?;
    let name = if multiple {
        "root.name()".into()
    } else {
        alloc::format!("{:?}", roots[0])
    };
    let parameters = if multiple { ", root: Root" } else { "" };
    let default_root = if multiple { "root, " } else { "" };
    let pass = if multiple { ", root" } else { "" };
    let field = if multiple { ", Root" } else { "" };
    let copy_root = if multiple { ", self.2" } else { "" };
    let argument = if multiple { "self.2, " } else { "" };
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
    pub fn document(&self{parameters}) -> ::arbeto::Document<'_, 'static> {{
        self.document_with_limits({default_root}::arbeto::ParseLimits::default())
    }}

    /// Set independent recognition limits for each changed region.
    /// Ordinary mismatches may also require runtime diagnostic work.
    pub fn document_with_limits(&self{parameters}, limits: ::arbeto::ParseLimits) -> ::arbeto::Document<'_, 'static> {{
        ::arbeto::__generated::document(&self.0, {name}, Regions(Parser::default(), limits{pass}), None)
    }}

    /// Use an interpreted editing rule only after an ordinary mismatch.
    /// Keep recovery alternatives out of the generated strict entry point.
    /// Work and nesting stops reject the update without retrying. The
    /// recovery allowance applies independently to each damaged record.
    pub fn recovering_document(&self{parameters}, editing: &str, limits: ::arbeto::ParseLimits, recovery_limit: usize)
        -> Result<::arbeto::Document<'_, 'static>, ::arbeto::RootError> {{
        let rule = self.0.root_rule(editing)?;
        Ok(::arbeto::__generated::document(&self.0, rule, Regions(Parser::default(), limits{pass}), Some(recovery_limit)))
    }}
}}

struct Regions(Parser, ::arbeto::ParseLimits{field});

impl ::arbeto::__generated::RegionParser for Regions {{
    fn fresh(&self) -> ::arbeto::__generated::Box<dyn ::arbeto::__generated::RegionParser> {{
        ::arbeto::__generated::Box::new(Self(Parser::default(), self.1{copy_root}))
    }}

    fn region<'s>(&mut self, source: &'s str, offset: usize, work: Option<&::arbeto::WorkBudget<'_>>)
        -> Result<::arbeto::Parse<'static, 's>, ReduceError<::core::convert::Infallible>>
    {{
        match work {{
            Some(work) => self.0.parse_with_budget({argument}source, offset, self.1, work),
            None => self.0.parse_with_limits({argument}source, offset, self.1),
        }}
    }}

    fn replace(&mut self, source: &str, offset: usize,
        store: &mut dyn FnMut(&::arbeto::Parse<'static, '_>))
        -> Result<(), ReduceError<::core::convert::Infallible>>
    {{
        self.0.parse_scoped_with_limits({argument}source, offset, self.1, store)
    }}

    fn release(&mut self) {{ self.0 = Parser::default(); }}
}}"#
    )
    .unwrap();
    Ok(output)
}
