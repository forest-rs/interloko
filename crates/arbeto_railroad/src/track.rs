//! Each track enters at (0, 0) and exits at (width, 0). Keeping the space
//! above and below the track separate lets nested loops stack without overlap.

use super::{BTreeSet, escape};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use arbeto::RuleExpression as Expr;
use core::fmt::Write;

pub(super) struct Track {
    pub width: usize,
    pub above: usize,
    pub below: usize,
    pub svg: String,
}

impl Track {
    pub fn expression(expr: &Expr<'_>, links: Option<&BTreeSet<&str>>, params: &[&str]) -> Self {
        let draw = |child: &Expr<'_>| Self::expression(child, links, params);
        match expr {
            Expr::Sequence(items) => Self::sequence(items.iter().map(draw)),
            Expr::Choice(items) => Self::choice(items.iter().map(draw)),
            Expr::Optional(item) => draw(item).bypass(),
            Expr::OneOrMore(item) => draw(item).repeat(),
            Expr::ZeroOrMore(item) => draw(item).repeat().bypass(),
            Expr::Rule(name) if params.contains(name) => {
                Self::atom(name, "rule").caption("parameter")
            }
            Expr::Rule(name) | Expr::Apply { rule: name, .. } => {
                let mut track = Self::atom(&expr.to_string(), "rule");
                if links.is_some_and(|names| names.contains(name)) {
                    track.svg = format!(r##"<a href="#rule-{}">{}</a>"##, escape(name), track.svg);
                }
                track
            }
            Expr::Super(_) => Self::atom(&expr.to_string(), "rule"),
            Expr::Literal(text) => Self::literal(text),
            Expr::AsciiCaselessLiteral(text) => Self::literal(text).caption("ignore ASCII case"),
            Expr::CharacterClass(_) => Self::atom(&expr.to_string(), "class"),
            Expr::Nest { open, body, close } => {
                Self::sequence([Self::literal(open), draw(body), Self::literal(close)])
                    .caption("nest")
            }
            Expr::Named { name, inner } => draw(inner).caption(&format!("{name}:")),
            Expr::Alternative { name, inner } => draw(inner).caption(&format!("#{name}")),
            Expr::Transform { input, .. } => draw(input),
            Expr::Cut(inner) => draw(inner).caption("cut"),
            // Lookahead inspects input without consuming the expression on the track.
            Expr::And(_) | Expr::Not(_) => Self::atom(&expr.to_string(), "test"),
            Expr::UntilLiteral(_) => Self::atom(&expr.to_string(), "class"),
            _ => Self::atom(&expr.to_string(), "test"),
        }
    }

    fn literal(value: &str) -> Self {
        if value.is_empty() {
            return Self::atom("ε", "test");
        }
        let mut visible = String::new();
        for ch in value.chars() {
            match ch {
                ' ' => visible.push('␣'),
                _ if ch.is_control() => visible.extend(ch.escape_debug()),
                _ => visible.push(ch),
            }
        }
        Self::atom(&visible, "literal")
    }

    fn atom(label: &str, kind: &str) -> Self {
        let width = 26
            + label
                .chars()
                .map(|ch| if ch.is_ascii() { 10 } else { 16 })
                .sum::<usize>();
        let mid = width / 2;
        let rx = if kind == "literal" { 16 } else { 6 };
        let svg = format!(
            r#"<g class="{kind}"><rect y="-16" width="{width}" height="32" rx="{rx}"/><text x="{mid}" y="5">{}</text></g>"#,
            escape(label)
        );
        Self {
            width,
            above: 16,
            below: 16,
            svg,
        }
    }

    fn place(&self, out: &mut String, x: usize, y: usize) {
        write!(out, r#"<g transform="translate({x} {y})">{}</g>"#, self.svg).unwrap();
    }

    fn caption(self, text: &str) -> Self {
        self.annotation("note", text)
    }

    pub(super) fn annotation(mut self, class: &str, text: &str) -> Self {
        let width = (text.chars().count() * 8 + 8).max(self.width);
        let mut svg = String::new();
        self.center(&mut svg, 0, 0, width);
        writeln!(
            svg,
            r#"<text class="{class}" x="{}" y="-{}">{}</text>"#,
            width / 2,
            self.above + 7,
            escape(text)
        )
        .unwrap();
        self.svg = svg;
        self.above += 20;
        self.width = width;
        self
    }

    fn center(&self, out: &mut String, x: usize, y: usize, width: usize) {
        let pad = (width - self.width) / 2;
        if pad > 0 {
            write!(
                out,
                r#"<path d="M{x} {y}h{pad} M{} {y}h-{pad}"/>"#,
                x + width
            )
            .unwrap();
        }
        self.place(out, x + pad, y);
    }

    fn sequence(items: impl IntoIterator<Item = Self>) -> Self {
        let mut row = Self {
            width: 0,
            above: 0,
            below: 0,
            svg: String::new(),
        };
        for item in items {
            if row.width > 0 {
                write!(row.svg, r#"<path d="M{} 0h30"/><polygon transform="translate({} 0)" points="-3,-4 4,0 -3,4"/>"#, row.width, row.width + 15).unwrap();
                row.width += 30;
            }
            item.place(&mut row.svg, row.width, 0);
            row.width += item.width;
            row.above = row.above.max(item.above);
            row.below = row.below.max(item.below);
        }
        row
    }

    pub(super) fn choice(items: impl Iterator<Item = Self>) -> Self {
        let rows: Vec<_> = items.collect();
        let inner = rows.iter().map(|row| row.width).max().unwrap_or(0);
        let width = inner + 64;
        let mut svg = format!(r#"<path d="M0 0h32 M{width} 0h-32"/>"#);
        let mut below = 0;
        for (i, row) in rows.iter().enumerate() {
            let y = if i == 0 { 0 } else { below + 22 + row.above };
            if i != 0 {
                write!(svg, r#"<path d="M0 0q12 0 12 12 V{} q0 12 12 12 h8 M{width} 0q-12 0 -12 12 V{} q0 12 -12 12 h-8"/>"#, y-12, y-12).unwrap();
            }
            row.center(&mut svg, 32, y, inner);
            below = y + row.below;
        }
        Self {
            width,
            above: rows.first().map_or(0, |r| r.above),
            below,
            svg,
        }
    }

    fn bypass(self) -> Self {
        let width = self.width + 56;
        let y = self.above + 22;
        let mut svg = format!(
            r#"<path d="M0 0h28 M{width} 0h-28 M0 0q12 0 12 -12 V-{} q0 -12 12 -12 H{} q12 0 12 12 V-12 q0 12 12 12"/>
<polygon transform="translate({} -{y})" points="-3,-4 4,0 -3,4"/>"#,
            y - 12,
            width - 24,
            width / 2
        );
        self.place(&mut svg, 28, 0);
        Self {
            width,
            above: y + 4,
            below: self.below,
            svg,
        }
    }

    fn repeat(self) -> Self {
        let width = self.width + 56;
        let y = self.below + 22;
        let mut svg = format!(
            r#"<path d="M0 0h28 M{width} 0h-28 M{} 0q12 0 12 12 V{} q0 12 -12 12 H24 q-12 0 -12 -12 V12 q0 -12 12 -12"/>
<polygon transform="translate({} {y})" points="3,-4 -4,0 3,4"/>"#,
            width - 24,
            y - 12,
            width / 2
        );
        self.place(&mut svg, 28, 0);
        Self {
            width,
            above: self.above,
            below: y + 4,
            svg,
        }
    }
}
