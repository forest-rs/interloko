//! Highlight source text or an existing syntax tree in file coordinates.
//!
//! Compile the selectors once for the grammar that parses the source.
//! Use [`visit`] for strict input and [`visit_tree`] for retained or
//! recovered syntax. [`visit_recovered`] can also highlight tokens inside
//! damaged regions. All three emit only the outermost selected spans.
//! Use [`visit_layers`] to color selected details inside a larger scope.
//!
//! ## Highlight an existing tree
//!
//! Compile [`Selectors`] once for the grammar. Each pair contains the
//! grammar layer name and selector text. Use `""` for a headerless grammar.
//! A binding such as `call:callee` takes precedence over `name`. Selecting
//! an enclosing rule covers its children, so select leaves for fine detail.
//!
//! ```
//! use arbeto::{Grammar, Selectors, Span, highlight};
//!
//! let grammar = Grammar::compile("
//!     rule call = callee:name `(` name `)`
//!     rule name token = [a-z]+
//! ")?;
//! let scopes = Selectors::highlights(&grammar, &[("", "
//!     call:callee @function
//!     name @variable
//! ")])?;
//! let parsed = grammar.parser().parse("call", "f(x)", 20)?;
//! let mut spans = Vec::new();
//! highlight::visit_tree(parsed.root(), &scopes, |item, scope| {
//!     spans.push((item.span, scope));
//! });
//! assert_eq!(spans, [
//!     (Span::new(20, 21), "function"),
//!     (Span::new(22, 23), "variable"),
//! ]);
//!
//! // Starting from source alone, use the same selectors and callback.
//! let mut fresh = Vec::new();
//! highlight::visit(&grammar, "call", "f(x)", 20, &scopes, |item, scope| {
//!     fresh.push((item.span, scope));
//! })?;
//! assert_eq!(fresh, spans);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! The same call accepts [`SyntaxTree::root`](crate::SyntaxTree::root)
//! and recovered regions. The callback receives byte ranges. Use
//! [`LineIndex`](crate::LineIndex) for line and column positions or
//! [`utf16_ranges`] for absolute offsets in JavaScript strings.
//!
//! ## Keep highlighting while the user types
//!
//! A generated parser can call [`visit_tree`] inside `parse_scoped` on
//! success. On a [syntax mismatch](crate::ReduceError::is_mismatch), reuse
//! the same selectors with a recovered tree. Recovery is extra work outside
//! the generated parser's limits.
//!
//! [`Parser::parse_repetition`](crate::Parser::parse_repetition) needs a
//! root of the form `item*` or `item+`. If the compiler's root also checks
//! an explicit end marker, give the editor its own entry in the same grammar.
//!
//! ```rust
//! use arbeto::{Grammar, Selectors, Span, highlight};
//!
//! let grammar = Grammar::compile(r"
//!     rule editing = declaration*
//!     rule declaration = key:name `=` number `;`
//!     rule name lexical token = [a-z]+
//!     rule number lexical token = [0-9]+
//!
//!     // In a damaged declaration, keep names and skip unknown characters.
//!     rule fragments = (name | [\s\S])*
//! ")?;
//! let rules = Selectors::highlights(&grammar, &[("", "
//!     declaration:key @property
//!     name @variable
//! ")])?;
//! let text = "x=1;broken=;y=2;";
//! let mut parser = grammar.parser();
//! let tree = parser.parse_repetition("editing", text, 20);
//! let mut spans = Vec::new();
//! highlight::visit_recovered(&mut parser, "fragments", tree.root(), &rules, |item, scope| {
//!     spans.push((item.span, scope));
//! });
//! assert_eq!(spans, [
//!     (Span::new(20, 21), "property"),
//!     (Span::new(24, 30), "variable"),
//!     (Span::new(32, 33), "property"),
//! ]);
//! assert_eq!(tree.errors.len(), 1);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Here the surrounding declarations still identify their keys. The damaged
//! region only identifies a name. Keep diagnostics from the original tree.
//! Without the second pass, [`visit_tree`] gives the skipped text the scope
//! `error`. In a language with strings or comments, match those before the
//! catch-all character so their contents do not look like code.

use crate::{
    Grammar, ParseError, Selectors, Span, SyntaxElement, SyntaxEvent, SyntaxKind, SyntaxNode,
};
use alloc::{string::String, vec::Vec};
use core::{fmt::Write, ops::Range};

/// Map successive highlight spans to absolute UTF-16 ranges for JavaScript
/// string slicing. Pass the full file, including any text before a region.
/// The converter uses constant space and scans the source in order.
///
/// Create a new converter for each pass. A reversed span, an overlap with
/// preceding output or an invalid UTF-8 boundary returns `None` without
/// advancing. For line and column positions use [`crate::LineIndex`].
///
/// ```rust
/// use arbeto::{Grammar, Selectors, highlight};
///
/// let grammar = Grammar::compile("rule name token = [a-z]+")?;
/// let rules = Selectors::highlights(&grammar, &[("", "name @variable")])?;
/// let source = "// 🦀\r\nname";
/// let mut range = highlight::utf16_ranges(source);
/// let mut spans = Vec::new();
/// highlight::visit(&grammar, "name", source, 0, &rules, |item, scope| {
///     spans.push((range(item.span).unwrap(), scope));
/// })?;
/// assert_eq!(spans, [(7..11, "variable")]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn utf16_ranges(source: &str) -> impl FnMut(Span) -> Option<Range<usize>> + '_ {
    let mut byte = 0;
    let mut offset = 0;
    let mut ascii_end = 0;
    move |span| {
        if span.start < byte || span.start > span.end || span.end > source.len() {
            return None;
        }
        // Check a short stretch ahead so adjacent tokens share one ASCII
        // check. A non-ASCII character only slows down the nearby spans.
        if span.end > ascii_end {
            let end = span.end.saturating_add(128).min(source.len());
            if source.as_bytes()[byte..end].is_ascii() {
                ascii_end = end;
            }
        }
        let (start, end) = if span.end <= ascii_end {
            (offset + (span.start - byte), offset + (span.end - byte))
        } else {
            let gap = source.get(byte..span.start)?;
            let text = source.get(span.start..span.end)?;
            let start = offset + gap.encode_utf16().count();
            (start, start + text.encode_utf16().count())
        };
        byte = span.end;
        offset = end;
        Some(start..end)
    }
}

/// Emit non-overlapping scopes in file coordinates. A binding takes precedence
/// over the child's own role. Selecting a branch covers its entire spelling.
///
/// # Panics
///
/// Panics if `offset + source.len()` exceeds [`usize::MAX`].
pub fn visit<'g, 's, 'r>(
    grammar: &Grammar<'g>,
    rule: &'g str,
    source: &'s str,
    offset: usize,
    rules: &Selectors<'r>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) -> Result<(), ParseError<'g>> {
    visit_source(&mut grammar.parser(), rule, source, offset, rules, emit)
}

fn visit_source<'g, 's, 'r>(
    parser: &mut crate::Parser<'_, 'g>,
    rule: &'g str,
    source: &'s str,
    offset: usize,
    rules: &Selectors<'r>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) -> Result<(), ParseError<'g>> {
    let mut select = scopes(rules, |_| false, emit);
    parser.visit(rule, source, offset, |event| {
        if let SyntaxEvent::Start(e) | SyntaxEvent::Token(e) = event {
            select(e);
        }
    })?;
    Ok(())
}

/// Highlight retained syntax in place, including a recovered tree or one
/// independent statement. Skipped bytes get `error`. Missing tokens have
/// no spelling and remain visible through the parser's diagnostics.
pub fn visit_tree<'g, 's, 'r>(
    root: SyntaxNode<'_, 'g, 's>,
    rules: &Selectors<'r>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) {
    let mut select = scopes(rules, |_| false, emit);
    for node in root.walk() {
        select(node.element());
    }
}

/// Visit the same highlights as [`visit_tree`] that overlap an absolute
/// byte window. Spans and spellings remain whole, including a highlight
/// that started before the window. Empty windows produce no output.
pub fn visit_tree_in<'g, 's, 'r>(
    root: SyntaxNode<'_, 'g, 's>,
    window: Span,
    rules: &Selectors<'r>,
    emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) {
    let mut select = scopes(rules, |_| false, emit);
    for node in root.walk_in(window) {
        select(node.element());
    }
}

/// Emit ordered, non-overlapping highlight runs clipped to a byte window.
/// A role for which `transparent` returns true lets selected children
/// override it. The enclosing role resumes after each child. Other roles
/// cover their entire subtree. Unselected gaps have no output.
///
/// Pass `root.span()` for the whole tree. Use UTF-8 boundaries for the
/// window if you slice the source with the resulting spans. An opaque
/// grammar token has no children, regardless of its highlighting policy.
///
/// ```rust
/// use arbeto::{Grammar, Selectors, Span, highlight};
/// let grammar = Grammar::compile("
///     rule string raw = ['] (escape | [a-z])* [']
///     rule escape raw = [%] [a-z]
/// ")?;
/// let rules = Selectors::highlights(&grammar, &[("", "
///     string @string
///     escape @string.escape
/// ")])?;
/// let tree = grammar.parser().parse("string", "'a%nb'", 10)?;
/// let mut runs = Vec::new();
/// highlight::visit_layers(tree.root(), Span::new(11, 15), &rules,
///     |role| role == "string", |span, role| runs.push((span, role)));
/// assert_eq!(runs, [
///     (Span::new(11, 12), "string"),
///     (Span::new(12, 14), "string.escape"),
///     (Span::new(14, 15), "string"),
/// ]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn visit_layers<'r>(
    root: SyntaxNode<'_, '_, '_>,
    window: Span,
    rules: &Selectors<'r>,
    transparent: impl FnMut(&'r str) -> bool,
    mut emit: impl FnMut(Span, &'r str),
) {
    let mut layers = Vec::<(usize, &'r str)>::new();
    let mut at = window.start;
    // Flush only up to the next selected start. Until then a deeper
    // selection could still take precedence over the current spelling.
    let mut advance = |layers: &mut Vec<(usize, &'r str)>, stop: usize| {
        while let Some(&(end, role)) = layers.last() {
            let until = end.min(stop);
            if at < until {
                emit(Span::new(at, until), role);
                at = until;
            }
            if end > stop {
                break;
            }
            layers.pop();
        }
        at = at.max(stop);
    };
    {
        let mut select = scopes(rules, transparent, |item, role| {
            advance(&mut layers, item.span.start);
            layers.push((item.span.end, role));
        });
        for node in root.walk_in(window) {
            select(node.element());
        }
    }
    advance(&mut layers, window.end);
}

/// Highlight a host tree, handing `@inject.language` spellings to a
/// caller-supplied highlighter. Select just the content, excluding any
/// delimiters. The resolver receives the suffix after `inject.`, the full
/// source slice and its file offset, and a callback for absolute runs.
/// It may use a generated parser or a runtime grammar.
///
/// Emit ordered, non-overlapping runs inside the slice. Invalid, empty or
/// overlapping runs are ignored. If the resolver emits no valid runs (for
/// example an unknown language or a strict mismatch), the original role
/// remains. Only whole runs overlapping `window` reach the caller.
/// The host controls recursive injections and any nesting limit.
///
/// ```rust
/// use arbeto::{Grammar, Selectors, Span, highlight};
/// let host = Grammar::compile("
///     rule snippet raw = `{` code `}`
///     rule code raw token = [^}]+
/// ")?;
/// let rules = Selectors::highlights(&host, &[("", "code @inject.math")])?;
/// let math = Grammar::compile("rule sum = number `+` number\nrule number token = [0-9]+")?;
/// let numbers = Selectors::highlights(&math, &[("", "number @number")])?;
/// let tree = host.parser().parse("snippet", "{1+23}", 40)?;
/// let mut runs = Vec::new();
/// highlight::visit_injected(tree.root(), tree.root().span(), &rules,
///     |language, text, offset, emit| {
///         if language == "math" {
///             let _ = highlight::visit(&math, "sum", text, offset, &numbers,
///                 |node, role| emit(node.span, role));
///         }
///     },
///     |span, role| runs.push((span, role)),
/// );
/// assert_eq!(runs, [(Span::new(41, 42), "number"), (Span::new(43, 45), "number")]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn visit_injected<'s, 'r>(
    root: SyntaxNode<'_, '_, 's>,
    window: Span,
    rules: &Selectors<'r>,
    mut resolve: impl FnMut(&str, &'s str, usize, &mut dyn FnMut(Span, &'r str)),
    mut emit: impl FnMut(Span, &'r str),
) {
    visit_tree_in(root, window, rules, |item, role| {
        if let Some(language) = role.strip_prefix("inject.") {
            let start = item.span.start;
            let mut next = start;
            resolve(language, item.text, start, &mut |span, scope| {
                if span.start < next
                    || span.start >= span.end
                    || span.end > item.span.end
                    || !item.text.is_char_boundary(span.start - start)
                    || !item.text.is_char_boundary(span.end - start)
                {
                    return;
                }
                next = span.end;
                if span.start < window.end && window.start < span.end {
                    emit(span, scope);
                }
            });
            if next != start {
                return;
            }
        }
        emit(item.span, role);
    });
}

/// Highlight a recovered tree, trying a second rule only on skipped text.
///
/// Use a parser and selectors for the same grammar as the tree. A
/// `fragments` rule should consume an entire damaged region. If it fails,
/// the region keeps its `error` scope. A successful match replaces that
/// scope even when no tokens were selected. The original diagnostics and
/// file offsets are preserved. See the [editor example](crate::highlight).
pub fn visit_recovered<'g, 's, 'r>(
    parser: &mut crate::Parser<'_, 'g>,
    fragments: &'g str,
    root: SyntaxNode<'_, 'g, 's>,
    rules: &Selectors<'r>,
    mut emit: impl FnMut(SyntaxElement<'g, 's>, &'r str),
) {
    visit_tree(root, rules, |item, role| {
        if matches!(item.kind, SyntaxKind::RecoveryError)
            && visit_source(
                parser,
                fragments,
                item.text,
                item.span.start,
                rules,
                &mut emit,
            )
            .is_ok()
        {
            return;
        }
        emit(item, role);
    });
}

// Both sources visit elements in preorder. Nonempty siblings are disjoint,
// so the next byte offset tells us which parents are still open.
fn scopes<'a, 'g, 's, 'r>(
    rules: &'a Selectors<'r>,
    mut transparent: impl FnMut(&'r str) -> bool + 'a,
    mut emit: impl FnMut(SyntaxElement<'g, 's>, &'r str) + 'a,
) -> impl FnMut(SyntaxElement<'g, 's>) + 'a
where
    'g: 'a,
    's: 'a,
{
    let mut parents: Vec<SyntaxElement<'g, 's>> = Vec::new();
    let mut covered_until = 0;
    move |element| {
        let span = element.span;
        if span.is_empty() || span.start < covered_until {
            return;
        }
        while parents.last().is_some_and(|e| e.span.end <= span.start) {
            parents.pop();
        }
        let scope = match element.kind {
            SyntaxKind::RecoveryError => Some("error"),
            _ => rules.resolve(&parents, element),
        };
        if let Some(scope) = scope {
            emit(element, scope);
            if !transparent(scope) {
                covered_until = span.end;
                return;
            }
        }
        if matches!(element.kind, SyntaxKind::Region | SyntaxKind::Rule { .. }) {
            parents.push(element);
        }
    }
}

fn write_scope(output: &mut String, element: SyntaxElement<'_, '_>, scope: &str) {
    writeln!(
        output,
        "{}..{} {scope} {:?}",
        element.span.start, element.span.end, element.text
    )
    .unwrap();
}

/// Render highlights as byte ranges, scope names and escaped source text.
pub fn render<'g>(
    grammar: &Grammar<'g>,
    rule: &'g str,
    source: &str,
    rules: &Selectors<'_>,
) -> Result<String, ParseError<'g>> {
    let mut output = String::new();
    visit(grammar, rule, source, 0, rules, |e, scope| {
        write_scope(&mut output, e, scope)
    })?;
    Ok(output)
}

/// Render highlights directly from a retained syntax tree.
pub fn render_tree(root: SyntaxNode<'_, '_, '_>, rules: &Selectors<'_>) -> String {
    let mut output = String::new();
    visit_tree(root, rules, |e, scope| write_scope(&mut output, e, scope));
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injections_cannot_escape_their_slice_or_cover_offscreen_gaps() {
        let grammar = Grammar::compile("rule code raw token = [a-zπ]+").unwrap();
        let rules = Selectors::highlights(&grammar, &[("", "code @inject.test")]).unwrap();
        let tree = grammar.parser().parse("code", "πabc", 10).unwrap();
        let mut out = Vec::new();
        visit_injected(
            tree.root(),
            Span::new(12, 14),
            &rules,
            |_, _, _, emit| {
                for span in [
                    Span::new(0, 15),
                    Span::new(10, 11),
                    Span::new(10, 12),
                    Span::new(11, 15),
                    Span::new(14, 15),
                ] {
                    emit(span, "inner");
                }
            },
            |s, r| out.push((s, r)),
        );
        assert!(out.is_empty());
        visit_injected(
            tree.root(),
            Span::new(12, 14),
            &rules,
            |_, _, _, _| {},
            |s, r| out.push((s, r)),
        );
        assert_eq!(out, [(Span::new(10, 15), "inject.test")]);
    }

    #[test]
    fn viewport_keeps_ancestor_roles_and_whole_captures() {
        let grammar = Grammar::compile(
            "rule file = call*
rule call = callee:name `(` name `)`
rule name token = [a-z]+",
        )
        .unwrap();
        let tree = grammar.parser().parse("file", "f(x)foo(bar)", 10).unwrap();
        let rules = Selectors::highlights(
            &grammar,
            &[("", "call @function\ncall:callee @name\nname @variable")],
        )
        .unwrap();
        let window = Span::new(19, 20);
        let mut matches = rules.matches_in(tree.root(), window);
        assert_eq!(
            matches.next().unwrap().capture("name").unwrap().text(),
            "foo"
        );
        assert_eq!(matches.next().unwrap().node.text(), "bar");
        assert!(matches.next().is_none());
        let mut output = Vec::new();
        visit_tree_in(tree.root(), window, &rules, |e, role| {
            output.push((e.text, role))
        });
        assert_eq!(output, [("foo(bar)", "function")]);
    }

    #[test]
    fn utf16_ranges_reject_bad_spans_without_losing_the_cursor() {
        let mut range = utf16_ranges("a🦀\r\n木β");
        assert_eq!(range(Span::new(0, 1)), Some(0..1));
        assert_eq!(range(Span::new(0, 5)), None);
        assert_eq!(range(Span::new(1, 2)), None);
        assert_eq!(range(Span::new(3, 5)), None);
        assert_eq!(range(Span::new(5, 1)), None);
        assert_eq!(range(Span::new(5, usize::MAX)), None);
        assert_eq!(range(Span::new(1, 6)), Some(1..4));
        assert_eq!(range(Span::new(6, 6)), Some(4..4));
        assert_eq!(range(Span::new(10, 12)), Some(6..7));
        assert_eq!(range(Span::new(12, 12)), Some(7..7));
    }

    #[test]
    fn utf16_ranges_match_string_slices_across_ascii_runs() {
        let source = alloc::format!("🦀{}e\u{301}木{}β", "x".repeat(300), "y".repeat(300));
        for step in [1, 2, 7, 128] {
            let mut range = utf16_ranges(&source);
            for (start, ch) in source.char_indices().step_by(step) {
                let end = start + ch.len_utf8();
                let units = source[..start].encode_utf16().count();
                assert_eq!(
                    range(Span::new(start, end)),
                    Some(units..units + ch.len_utf16())
                );
            }
        }
    }

    #[test]
    fn selectors_override_fallback_and_visitors_agree_on_offsets() {
        let grammar = Grammar::compile(
            "grammar sample
             rule item = key:`let` name `;`
             rule name token = [a-z]+",
        )
        .unwrap();
        let file = "
            item:key @keyword
            `let` @other
            `;` @punctuation
        ";
        let rules = Selectors::highlights(&grammar, &[("sample", file)])
            .unwrap()
            .with_fallback(|e| match e.kind {
                SyntaxKind::Trivia { .. } if e.alternative_name == Some("comment") => {
                    Some("comment")
                }
                SyntaxKind::Literal { .. } | SyntaxKind::Token { .. } => Some("other"),
                _ => None,
            });
        let source = "// π\nlet abc;";
        let mut spans = Vec::new();
        visit(&grammar, "item", source, 5, &rules, |e, role| {
            spans.push((e.span, role))
        })
        .unwrap();
        assert_eq!(
            spans,
            [
                (Span::new(5, 10), "comment"),
                (Span::new(11, 14), "keyword"),
                (Span::new(15, 18), "other"),
                (Span::new(18, 19), "punctuation")
            ]
        );
        let tree = grammar.parser().parse("item", source, 5).unwrap();
        let mut retained = Vec::new();
        visit_tree(tree.root(), &rules, |e, role| retained.push((e.span, role)));
        assert_eq!(retained, spans);
    }

    #[test]
    fn a_bound_branch_covers_its_leaves_but_not_its_sibling() {
        let grammar = Grammar::compile(
            "grammar example
            rule item = key:pair letter
            rule pair = letter letter
            rule letter token = [a-z]",
        )
        .unwrap();
        let rules = Selectors::highlights(
            &grammar,
            &[("example", "item:key @key\npair @pair\nletter @letter")],
        )
        .unwrap();
        let mut spans = Vec::new();
        visit(&grammar, "item", "abc", 10, &rules, |e, scope| {
            spans.push((e.span, scope));
        })
        .unwrap();
        assert_eq!(
            spans,
            [(Span::new(10, 12), "key"), (Span::new(12, 13), "letter")]
        );
    }

    #[test]
    fn failed_fragment_does_not_duplicate_a_matched_prefix() {
        let grammar = Grammar::compile(
            "
        rule file = entry*
        rule entry = name `;`
        rule name lexical token = [a-z]+
    ",
        )
        .unwrap();
        let rules = Selectors::highlights(&grammar, &[("", "name @variable")]).unwrap();
        let mut parser = grammar.parser();
        let parsed = parser.parse_repetition("file", "a;broken?;b;", 23);
        let mut spans = Vec::new();
        visit_recovered(&mut parser, "name", parsed.root(), &rules, |e, role| {
            spans.push((e.text, e.span, role));
        });
        assert_eq!(
            spans,
            [
                ("a", Span::new(23, 24), "variable"),
                ("broken?;", Span::new(25, 33), "error"),
                ("b", Span::new(33, 34), "variable"),
            ]
        );
    }
}
