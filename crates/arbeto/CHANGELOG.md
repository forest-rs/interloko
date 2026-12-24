<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

[Arbeto 0.1.0](#010-2026-12-24) is the first release.

## [Unreleased]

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
