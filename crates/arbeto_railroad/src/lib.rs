//! Draw railroad diagrams from a compiled [`Grammar`].
//!
//! [`html`] connects the effective rules of a grammar, including any dialect
//! layers. [`svg`] draws a single expression for embedding in documentation.
//! Use [`Trace::parse`] to annotate diagrams with evidence from a sample.
//! The renderers return self-contained markup without scripts or external assets.
//!
//! ```rust
//! use arbeto::Grammar;
//!
//! let grammar = Grammar::compile("
//!     rule list = item (`,` item)*
//!     rule item token = [a-z]+
//! ").unwrap();
//! let page = arbeto_railroad::html(&grammar);
//! let list = grammar.effective_rule("list").unwrap();
//! let image = arbeto_railroad::svg(list.rule);
//! assert!(page.contains("href=\"#rule-item\""));
//! assert!(image.starts_with("<svg "));
//! ```

#![no_std]

extern crate alloc;

mod trace;
mod track;
pub use trace::Trace;

use alloc::{
    borrow::ToOwned,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
};
use arbeto::{Grammar, SourceAuthoredRule};
use core::fmt::Write as _;
use track::Track;

const STYLE: &str = include_str!("track.css");

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn title(rule: &SourceAuthoredRule<'_>) -> String {
    let mut name = rule.name.to_owned();
    if !rule.params.is_empty() {
        write!(name, "<{}>", rule.params.join(", ")).unwrap();
    }
    escape(&name)
}

/// Draw one rule as a self-contained SVG with embedded styles.
///
/// Captions show bindings, alternative names, cuts and nesting. The track
/// describes the input expression, leaving actions and automatic trivia implicit.
#[must_use]
pub fn svg(rule: &SourceAuthoredRule<'_>) -> String {
    diagram(
        rule,
        Track::expression(&rule.expression, None, &rule.params),
        false,
    )
}

fn diagram(rule: &SourceAuthoredRule<'_>, rail: Track, embedded: bool) -> String {
    let name = title(rule);
    let description = escape(&rule.expression.to_string());
    let width = rail.width + 112;
    let height = rail.above + rail.below + 48;
    let y = rail.above + 24;
    let end = width - 24;
    let (role, style) = if embedded {
        ("group", "")
    } else {
        ("img", STYLE)
    };
    let inner = rail.svg;
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" role="{role}">
<title>{name}</title><desc>{description}</desc><style>{style}</style>
<rect width="100%" height="100%" class="paper"/>
<g transform="translate(0 {y})">
<path d="M24 0h32 M{end} 0h-32"/>
<circle cx="24" cy="0" r="5"/><circle cx="{end}" cy="0" r="5" class="end"/>
<g transform="translate(56 0)">{inner}</g>
</g></svg>"#
    )
}

/// Draw the effective grammar as a linked HTML page.
///
/// Each rule links to its callers and shows its expression, including actions.
/// Leading `///` comments on the effective declaration appear as plain text.
/// After a list edit these comments belong to the most recent edit.
/// References to shadowed or ambiguous definitions stay unlinked.
#[must_use]
pub fn html(grammar: &Grammar<'_>) -> String {
    atlas(grammar, None)
}

fn atlas(grammar: &Grammar<'_>, trace: Option<&Trace<'_, '_>>) -> String {
    let name = escape(grammar.name().unwrap_or("Grammar"));
    let rules = grammar.effective_rules();
    let graph = grammar.analyze();
    let mut callers = BTreeMap::<_, BTreeSet<_>>::new();
    for entry in &rules {
        for call in graph.calls(entry.declaration_id).unwrap() {
            if let Some(target) = call.target {
                callers.entry(target).or_default().insert(entry.rule.name);
            }
        }
    }
    let mut page = format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{name} · Arbeto</title><style>{STYLE}{}</style>
<body><nav><strong>ARBETO</strong><h1>{name}</h1><p>{} rules</p>"#,
        include_str!("atlas.css"),
        rules.len()
    );
    for entry in &rules {
        let name = escape(entry.rule.name);
        write!(page, r##"<a href="#rule-{name}">{name}</a>"##).unwrap();
    }
    page.push_str(r#"</nav><main><header><b>Railroad diagrams</b>
<p>Read left to right. Choices are tried from the top down. Follow a blue rule to its definition.</p>
<span>Rule</span> <span>Literal</span> <span>Class</span> <span>Condition</span></header>"#);
    if let Some(trace) = trace {
        trace.summary(&mut page);
    }
    for entry in rules {
        let rule = entry.rule;
        let id = escape(rule.name);
        let heading = title(rule);
        let owner = escape(entry.owner_grammar.unwrap_or(""));
        // Local helpers and super calls can refer to shadowed declarations.
        // Only link a name if all its occurrences resolve to the visible rule.
        let calls = graph.calls(entry.declaration_id).unwrap();
        let mut links: BTreeSet<_> = calls.iter().map(|call| call.name).collect();
        for call in calls {
            if grammar.effective_rule(call.name).map(|r| r.declaration_id) != call.target {
                links.remove(call.name);
            }
        }
        let draw = |expr| Track::expression(expr, Some(&links), &rule.params);
        let rail = if let Some(trace) = trace {
            // Pair branches in display order, retaining their authored IDs
            // even when a dialect prepended or reordered alternatives.
            let alternatives = rule.expression.alternatives();
            let mut rows = alternatives
                .iter()
                .zip(grammar.alternative_ids(entry.id))
                .map(|(expr, id)| trace.mark(draw(expr), id));
            if alternatives.len() == 1 {
                rows.next().unwrap()
            } else {
                Track::choice(rows)
            }
        } else {
            draw(&rule.expression)
        };
        let track = diagram(rule, rail, true);
        let body = escape(&rule.expression.to_string());
        writeln!(page, r##"<section id="rule-{id}"><h2><a href="#rule-{id}">{heading}</a><small>{owner}</small></h2>"##).unwrap();
        let declaration = grammar.declaration(entry.declaration_id).unwrap();
        let mut docs = declaration.documentation();
        if let Some(first) = docs.next() {
            write!(page, "<p>{}", escape(first)).unwrap();
            for line in docs {
                write!(page, "\n{}", escape(line)).unwrap();
            }
            page.push_str("</p>");
        }
        writeln!(page, r#"<div>{track}</div><details><summary>Expression</summary><code>{body}</code></details>"#).unwrap();
        if let Some(names) = callers.get(&entry.declaration_id) {
            page.push_str("<footer>Used by");
            for name in names {
                let name = escape(name);
                write!(page, r##" <a href="#rule-{name}">{name}</a>"##).unwrap();
            }
            page.push_str("</footer>");
        }
        page.push_str("</section>");
    }
    page.push_str("</main></body></html>");
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use arbeto::parse_grammar_source;

    #[test]
    fn linked_rules_follow_dispatch_and_keep_shadowed_helpers_unlinked() {
        let mut grammar = Grammar::compile(
            "
            grammar base
            rule pair = item helper item
            rule helper local = [0]
            rule item = [a]
            end
        ",
        )
        .unwrap();
        grammar
            .push_layer(parse_grammar_source(
                "
            grammar dialect extends base
            /// A <button> & another
            /// button.
            rule item := [b]
            rule helper := [1]
            end
        ",
            ))
            .unwrap();
        let page = html(&grammar);
        let section = |name: &str| {
            page.split_once(&format!("id=\"rule-{name}\""))
                .unwrap()
                .1
                .split_once("</section>")
                .unwrap()
                .0
        };
        assert!(section("pair").contains("href=\"#rule-item\""));
        assert!(!section("pair").contains("href=\"#rule-helper\""));
        assert!(section("item").contains("[b]"));
        assert!(section("item").contains("A &lt;button&gt; &amp; another\nbutton."));
        assert_eq!(section("item").matches(">pair</a>").count(), 1);
        assert!(!section("helper").contains(">pair</a>"));
    }

    #[test]
    fn standalone_svg_escapes_text_and_preserves_labels_and_predicates() {
        let grammar = Grammar::compile(
            "
            rule item = key:name ^`<&>` !name #tag | name
            rule name token = [a-z]+
        ",
        )
        .unwrap();
        let output = svg(grammar.effective_rule("item").unwrap().rule);
        assert!(output.starts_with("<svg "));
        for label in ["&lt;&amp;&gt;", "key:", "#tag", "cut", "!name"] {
            assert!(output.contains(label), "{label}");
        }
        assert!(!output.contains("href="));
        assert!(!output.contains("<&>"));
    }

    #[test]
    fn headerless_json_handles_nested_groups_and_repetition() {
        let grammar =
            Grammar::compile(include_str!("../../../examples/arbeto_codegen/json.arbeto")).unwrap();
        let page = html(&grammar);
        assert_eq!(
            page.matches("<section ").count(),
            grammar.effective_rules().len()
        );
        assert!(page.contains(">nest</text>"));
        assert!(page.contains("href=\"#rule-member\""));
        assert!(page.contains(">#array</text>"));
    }
}
