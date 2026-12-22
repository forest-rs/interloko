//! Offer whitespace choices for a complete verb. Keep the spelling and
//! ownership of every token, including comments, through both passes.

use arbeto::{Grammar, Span, SyntaxElement, SyntaxKind, SyntaxNode};

use crate::layout::{Doc, Docs};
use crate::{Rules, invalid_verb};

const ROLES: &[&str] = &["infix", "delimited"];

pub(super) fn rules(grammar: &Grammar<'_>) -> Result<Rules<'static>, String> {
    Rules::compile(
        grammar,
        "format",
        &[
            ("lambdamoo", include_str!("../lambdamoo/format.arbeto")),
            ("maps", include_str!("../maps/format.arbeto")),
            ("toaststunt", include_str!("../toaststunt/format.arbeto")),
        ],
        |role| ROLES.contains(&role),
    )
}

pub(super) fn format(
    grammar: &Grammar<'_>,
    rules: &Rules,
    source: &str,
    width: usize,
) -> Result<String, String> {
    let mut parser = grammar.parser();
    let parsed = parser
        .parse("verb", source, 0)
        .map_err(|e| invalid_verb(grammar, source, e.span.start))?;
    let (docs, root) = document(rules, parsed.root());
    let Some(candidate) = docs.render(root, width) else {
        // Preserve the whole verb if the layout budget is exhausted.
        return Ok(source.to_owned());
    };
    drop(docs);
    if candidate != source {
        let reparsed = parser
            .parse("verb", &candidate, 0)
            .map_err(|_| "formatting produced invalid syntax")?;
        if !shape(parsed.root()).eq(shape(reparsed.root())) {
            return Err("formatting changed the syntax of the verb".into());
        }
        let (docs, root) = document(rules, reparsed.root());
        if docs.render(root, width).as_deref() != Some(&candidate) {
            return Err("formatting did not stabilize".into());
        }
    }
    Ok(candidate)
}

fn whitespace(n: SyntaxNode<'_, '_, '_>) -> bool {
    matches!(n.element().kind, SyntaxKind::Trivia { .. })
        && n.element().alternative_name == Some("whitespace")
}

// Preorder plus child counts determines the tree. Erase changed byte spans
// and branch text, retaining labels, bindings, origins and exact leaves.
fn shape<'a, 'g, 's>(
    root: SyntaxNode<'a, 'g, 's>,
) -> impl Iterator<Item = (SyntaxElement<'g, 's>, usize)> {
    root.walk().filter(|&n| !whitespace(n)).map(|n| {
        let mut e = n.element();
        e.span = Span::new(0, 0);
        if n.subtree_len() > 1 {
            e.text = "";
        }
        (e, n.children().filter(|&c| !whitespace(c)).count())
    })
}

// A flat parent needs the flat spelling of each nested call. A broken
// parent lets the resolver choose again at the new starting column.
#[derive(Clone, Copy)]
struct Item {
    flat: Doc,
    flexible: Doc,
}

impl Item {
    fn fixed(doc: Doc) -> Self {
        Self {
            flat: doc,
            flexible: doc,
        }
    }
}

struct Builder<'a, 's> {
    rules: &'a Rules<'a>,
    docs: Docs<'s>,
    source: &'s str,
    base: usize,
    scanned: usize,
    indent: usize,
    // Reuse one stack for the children of all unfinished sequences.
    parts: Vec<Item>,
    line: Doc,
    space: Doc,
}

pub(super) fn document<'s>(rules: &Rules, root: SyntaxNode<'_, '_, 's>) -> (Docs<'s>, Doc) {
    let mut docs = Docs::default();
    let source = root.text();
    let mut line = docs.line();
    if source.contains("\r\n") {
        let cr = docs.text("\r");
        line = docs.concat([cr, line]);
    }
    let space = docs.text(" ");
    let mut builder = Builder {
        rules,
        docs,
        source,
        base: root.span().start,
        scanned: 0,
        indent: indentation(source),
        parts: Vec::new(),
        line,
        space,
    };
    let body = builder.item(root, rules.get(root.element()), 0, false);
    (builder.docs, body.flexible)
}

fn indentation(line: &str) -> usize {
    line.chars().take_while(|&c| c == ' ' || c == '\t').count()
}

impl<'s> Builder<'_, 's> {
    fn item(
        &mut self,
        node: SyntaxNode<'_, '_, 's>,
        role: Option<&str>,
        depth: usize,
        nested: bool,
    ) -> Item {
        // Beyond the example's recursion budget, leave the subtree intact.
        if node.subtree_len() == 1 || depth >= 96 {
            return Item::fixed(self.docs.text(node.text()));
        }
        if role == Some("delimited") {
            return self.group(node, depth, nested);
        }

        let from = self.parts.len();
        let mut prev = node.span().start;
        let mut after_infix = false;
        for child in node.children().filter(|&c| !whitespace(c)) {
            let role = self.rules.child(node.element(), child.element());
            let infix = role == Some("infix");
            let gap = node.text_at(Span::new(prev, child.span().start)).unwrap();
            if (infix || after_infix) && !gap.contains(['\n', '\r']) {
                self.parts.push(Item::fixed(self.space));
            } else if !gap.is_empty() {
                self.parts.push(Item::fixed(self.docs.text(gap)));
            }
            let item = self.item(child, role, depth + 1, nested);
            self.parts.push(item);
            after_infix = infix;
            prev = child.span().end;
        }
        if prev < node.span().end {
            let gap = node.text_at(Span::new(prev, node.span().end)).unwrap();
            self.parts.push(Item::fixed(self.docs.text(gap)));
        }
        let parts = &self.parts[from..];
        let flat = self.docs.concat(parts.iter().map(|p| p.flat));
        let flexible = if parts.iter().any(|p| p.flat != p.flexible) {
            self.docs.concat(parts.iter().map(|p| p.flexible))
        } else {
            flat
        };
        self.parts.truncate(from);
        Item { flat, flexible }
    }

    fn group(&mut self, node: SyntaxNode<'_, '_, 's>, depth: usize, nested: bool) -> Item {
        let children: Vec<_> = node.children().filter(|&n| !whitespace(n)).collect();
        let [open, contents @ .., close] = children.as_slice() else {
            return Item::fixed(self.docs.text(node.text()));
        };
        // Calls and lists wrap an arguments rule. A map owns its entries directly.
        let args;
        let (parent, contents) = if let [a] = contents
            && a.is_rule("arguments")
        {
            args = a.children().filter(|&n| !whitespace(n)).collect::<Vec<_>>();
            (*a, &args[..])
        } else {
            (node, contents)
        };
        // A comment can belong to either neighbour. Leave its group untouched.
        if contents.is_empty()
            || contents
                .iter()
                .any(|n| matches!(n.element().kind, SyntaxKind::Trivia { .. }))
        {
            return Item::fixed(self.docs.text(node.text()));
        }

        let open = self.docs.text(open.text());
        let close = self.docs.text(close.text());
        let mut flat = vec![open];
        let mut broken = vec![self.line];
        for &arg in contents {
            if matches!(arg.element().kind, SyntaxKind::Literal { value: "," }) {
                let comma = self.docs.text(arg.text());
                flat.extend([comma, self.space]);
                broken.extend([comma, self.line]);
            } else {
                let role = self.rules.child(parent.element(), arg.element());
                let item = self.item(arg, role, depth + 1, true);
                flat.push(item.flat);
                broken.push(item.flexible);
            }
        }
        flat.push(close);
        let flat = self.docs.concat(flat);
        let lines = self.docs.concat(broken);
        let lines = self.docs.nest(4, lines);
        let mut wrapped = self.docs.concat([open, lines, self.line, close]);
        if !nested {
            // Outer groups occur in source order. Only inspect new bytes
            // to avoid rescanning long lines with many neighbouring calls.
            let start = node.span().start - self.base;
            if let Some((_, line)) = self.source[self.scanned..start].rsplit_once('\n') {
                self.indent = indentation(line);
            }
            self.scanned = start;
            wrapped = self.docs.nest(self.indent, wrapped);
        }
        Item {
            flat,
            flexible: self.docs.choice(flat, wrapped),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(dialect: Option<&str>, source: &str, width: usize) -> String {
        let grammar = crate::dialect(dialect);
        let rules = rules(&grammar).unwrap();
        let result = format(&grammar, &rules, source, width).unwrap();
        assert_eq!(format(&grammar, &rules, &result, width).unwrap(), result);
        result
    }

    #[test]
    fn reparsing_alone_would_allow_a_word_operator_to_disappear() {
        let grammar = crate::dialect(None);
        let mut parser = grammar.parser();
        let membership = parser.parse("verb", "return x in y;", 0).unwrap();
        let identifier = parser.parse("verb", "return xiny;", 0).unwrap();
        assert!(!shape(membership.root()).eq(shape(identifier.root())));
        assert_eq!(rendered(None, "return x  in\ty;", 80), "return x in y;");
    }

    #[test]
    fn dialects_share_spacing_but_distinguish_two_uses_of_the_same_token() {
        assert_eq!(
            rendered(Some("--toaststunt"), "return a[^]^b<<-c-d;", 80),
            "return a[^] ^ b << -c - d;"
        );
        for flag in ["--moor", "--toaststunt"] {
            assert_eq!(
                rendered(Some(flag), "return [x->1,y->2];", 80),
                "return [x -> 1, y -> 2];"
            );
        }
    }

    #[test]
    fn binding_selects_a_group_without_changing_other_calls_to_the_same_rule() {
        let grammar = Grammar::compile(
            "grammar demo
            rule verb = first:list `;` list
            rule list = `(` `a` `,` `b` `)`",
        )
        .unwrap();
        let rules = Rules::compile(
            &grammar,
            "format",
            &[("demo", "verb:first @delimited")],
            |_| true,
        )
        .unwrap();
        assert_eq!(
            format(&grammar, &rules, "(a,b);(a,b)", 80).unwrap(),
            "(a, b);(a,b)"
        );
    }

    #[test]
    fn a_fitting_call_may_need_to_break_for_its_suffix() {
        let source = "return foo(a,b)+c;";
        assert_eq!(rendered(None, source, 21), "return foo(a, b) + c;");
        assert_eq!(
            rendered(None, source, 16),
            "return foo(\n    a,\n    b\n) + c;"
        );
    }

    #[test]
    fn nested_groups_keep_their_own_choices_and_the_input_line_ending() {
        let source = "  return f(g(a,b),{1,2+3});\r\n";
        assert_eq!(
            rendered(None, source, 18),
            "  return f(\r\n      g(a, b),\r\n      {1, 2 + 3}\r\n  );\r\n"
        );
    }

    #[test]
    fn preserve_comment_attachment_token_spelling_and_hard_breaks() {
        let source = "return f(x, /* π */ y)+\r\n\t\"a+b\"; /*tail*/";
        assert_eq!(
            rendered(None, source, 10),
            "return f(x, /* π */ y) +\r\n\t\"a+b\"; /*tail*/"
        );
        assert_eq!(
            rendered(None, "return f(/*empty*/)+g(x/*last*/);", 8),
            "return f(/*empty*/) + g(x/*last*/);"
        );
    }

    #[test]
    fn preserve_the_complete_verb_on_budget_exhaustion() {
        let grammar = crate::dialect(None);
        let rules = rules(&grammar).unwrap();
        let source = format!(
            "return f(a,b)+\"{}\";",
            "x".repeat(crate::layout::DEFAULT_BUDGET)
        );
        let parse = grammar.parser().parse("verb", &source, 0).unwrap();
        let (docs, root) = document(&rules, parse.root());
        assert!(docs.render(root, 16).is_none());
        assert_eq!(format(&grammar, &rules, &source, 16).unwrap(), source);
    }

    #[test]
    fn never_return_a_formatted_prefix_of_a_malformed_verb() {
        let grammar = crate::dialect(None);
        let rules = rules(&grammar).unwrap();
        assert_eq!(
            format(&grammar, &rules, "x=1;\nreturn +;", 80).unwrap_err(),
            "2:8: invalid verb"
        );
    }

    #[test]
    #[ignore = "set LAMBDACORE_DB to the uncompressed LambdaCore-17May04.db"]
    fn lambda_core_layouts() {
        let path = std::env::var_os("LAMBDACORE_DB").expect("set LAMBDACORE_DB");
        let file = std::fs::read_to_string(path).unwrap();
        let grammar = crate::dialect(None);
        let rules = rules(&grammar).unwrap();
        let mut count = 0;
        let mut changed = [0; 2];
        crate::textdump::visit(&file, |address, before| {
            let source = before.syntax.root().find_rule("verb").unwrap().text();
            for (width, edits) in [40, 80].into_iter().zip(&mut changed) {
                let text = format(&grammar, &rules, source, width)
                    .unwrap_or_else(|e| panic!("{address} at width {width} failed with {e}"));
                *edits += usize::from(text != source);
                let after = crate::Verb::parse(&grammar, &text, 0).unwrap();
                after.ast.check(after.syntax.root());
                assert_eq!(before.ast.root(), after.ast.root(), "{address}");
                for id in before.ast.ids() {
                    assert_eq!(before.ast[id].kind, after.ast[id].kind, "{address}");
                    assert_eq!(before.ast.children(id), after.ast.children(id), "{address}");
                }
            }
            count += 1;
        })
        .unwrap();
        assert_eq!(count, 1727);
        assert!(changed[0] > changed[1] && changed[1] > 0);
        println!("{count} verbs, {changed:?} changed at widths 40 and 80");
    }
}
