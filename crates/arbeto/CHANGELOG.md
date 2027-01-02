<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

[Arbeto 0.1.0](#010-2026-12-24) is the first release.

## [Unreleased]

### Added

- Share a cancellable `WorkBudget` across parsing, reduction, diagnostic
  replay and recovery, including calls to generated parsers. Document
  updates, splices and replacements keep the old revision on interruption.
- Find expensive grammar decisions with `Parser::profile` or `arbeto profile`.
  Inspect failed matches, lookahead and memo hits by declaration.
- Track untouched records across explicit edits with `RegionAnchor` and
  distinguish trivia, spelling and structural edits with
  `Document::replace_region_with_diff`.
- Check individual recovery markers with `SyntaxNode::is_recovered` or a whole
  subtree with `contains_recovery`. Inspect `from_editing_layer` and
  `RecoveryReport::editing_root` to see where editing rules ran.
- Generate a shared typed reducer for several entry rules with
  `codegen::typed_parser`. Match rules, alternatives and binding names as
  enums and read the source span and output range of each capture.
- Walk a viewport with `SyntaxNode::walk_in`, `Selectors::matches_in` and
  `highlight::visit_tree_in`. Caret lookup skips disjoint subtrees too.
- Select children and descendants with `>` and `>>`, capture nested bindings,
  and specialize roles with `if` spelling tests in runtime and generated tables.
- Color details inside enclosing spans with `highlight::visit_layers`, route
  embedded languages through `visit_injected` and resolve lexical references
  with `locals::references`.
- Retry damaged generated records with a separate editing rule through
  `Language::recovering_document`. Name expectations with `@expect` for
  display or localization.
- Open a framed document in parallel with `Document::load_with`.
  The host schedules the batches and receives one editable document.
- Visit visible records with `Document::regions_in` and find diagnostics
  with `Document::error_regions` without walking the entire document.
- Generate one `Language` for several document roots with
  `codegen::document_roots`. Each document keeps its own limits and revision.
- Insert, delete, split or join framed records with `Document::splice_regions`.
  Only the affected window needs source text and new region boundaries.
- Generate static query and highlight tables with `codegen::selectors`.
  Use them with generated parsers without loading a grammar at runtime.
- Highlight skipped text with a fragment rule using
  `highlight::visit_recovered` while preserving the original diagnostics.
- Generate typed views for several rules in one module with `codegen::views`.
  Match labeled alternatives exhaustively and read checked captures.
  Use `codegen::views_from` to discover rules from entry points.
  Both support typed child captures and `view.syntax()` for source locations.
- Generate one parser for several entry rules with `codegen::parser_roots`.
  Switch between them with a typed `Root` while reusing parser storage.
  Use `codegen::parser_roots_with_reductions` to filter callbacks.
- Select anonymous literals in queries and highlighting files with a
  backtick-quoted spelling, such as `` `&&` @operator ``.
- Check `ReduceError::is_mismatch` before replaying for diagnostics. Use
  `ReduceError::offset` to locate a stop without parsing its message.
- Use `lexical` to skip leading trivia while keeping a spelling contiguous.
  Combine it with `token` to emit a single named leaf.
- Read leading `///` comments with `SourceAuthoredRule::documentation`.
  Documentation on an inline or collapsed rule leaves tree shape unchanged.
- Select which rules call the reducer at build time with
  `codegen::parser_with_reductions`. The same parser still builds complete
  lossless trees.
- Generate a `Language` with `codegen::document` to edit independent
  records. The generated parser handles successful matches. The same
  grammar supplies diagnostics, highlighting and formatting.
- Inspect a generated tree with `Parser::parse_scoped` and reuse its
  storage on the next call.
- Mark nested groups with `nest` and set work and nesting limits per
  generated parse or reduction. A nesting error points to the opening
  delimiter that exceeded the limit.
- Apply byte edits to a `LineIndex` with `replace` and keep converting
  positions in UTF-8, UTF-16 or UTF-32.
- Convert ordered highlights to JavaScript string offsets with
  `highlight::utf16_ranges` without allocating a lookup table.
- Highlight comments and directives separately with selectors such as
  `trivia#comment` when the trivia rule calls each helper directly.
- Group selected nodes with their direct captures using `Selectors::matches`.
  Repeated bindings keep their source order, including in nested matches.

### Changed

- Repeated choices inside tokens scan consecutive characters together
  when a character class cannot overlap an earlier alternative. This
  speeds up strings with escapes in both interpreted and generated parsers.
- `Document::region` and the `regions` iterator return views with current
  file coordinates. Changing one record's length updates the position
  index without visiting later records or their diagnostics.
- `LineIndex` stores character widths and line breaks independently of
  the source text. Inserting or deleting lines now updates only the
  affected pages and their ancestors, even when a block splits.

### Removed

- The LF-only `line_column_at_byte_offset` helper.

### Fixed

- Selectors recognize bindings in the body of `nest(...)`.
- Generated parsers can reuse shared prefixes reached through
  left-recursive expression rules. Generated syntax trees share large
  subtrees across retries so nested expressions can fit the default
  work limit without repeatedly copying their contents.
- Generated parsers remember failed shared operands too, so a malformed
  nested expression can report the mismatch without repeatedly trying
  the same operand.

## [0.1.0][] (2026-12-24)

Arbeto is a parser for composable grammars. It requires Rust 1.91 or
newer and works with `no_std` and `alloc`.

### Added

- Compile a grammar at runtime and compose dialects by adding, replacing
  or removing alternatives. Trace a match to its original declaration.
- Parse into a lossless syntax tree, visit the events of a successful
  match, or reduce rules directly into application values.
- Explain failures with expected input, enclosing rules and byte spans.
  Recover at grammar-defined boundaries and convert spans to editor
  positions in UTF-8, UTF-16 or UTF-32.
- Retain syntax across edits with `Document` and parse growing input with
  `AppendSession`.
- Highlight syntax with selectors. Enable `format` for layout, checked
  whitespace edits and cursor mapping.
- Generate Rust parsers and typed binding views for fixed grammars with
  `codegen` in build dependencies and `generated` in target dependencies.

[Unreleased]: https://github.com/forest-rs/interloko/compare/arbeto-0.1.0...HEAD
[0.1.0]: https://github.com/forest-rs/interloko/releases/tag/arbeto-0.1.0
