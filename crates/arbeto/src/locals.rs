//! Resolve lexical references in source order using a separate selector file.
//!
//! Assign `@local.scope` to a block, `@local.definition` to each declaration
//! name and `@local.reference` to each use. Select the name itself with a
//! rule or path. A bare binding is a capture, not an independent match.
//! For a definition in a child rule use `parameters > name`.
//!
//! This pass uses exact spelling, nearest enclosing scope and declarations
//! visible from their position onward. Languages with hoisting, imports or
//! case folding can implement their own policy with [`Selectors::matches`].
//!
//! ```rust
//! use arbeto::{Grammar, Selectors, locals};
//! let grammar = Grammar::compile("
//!     rule file = declaration use use
//!     rule declaration = `let` name
//!     rule use = name
//!     rule name lexical token = [a-z]+
//! ")?;
//! let rules = Selectors::compile(&grammar, "locals", &[("", "
//!     declaration > name @local.definition
//!     use > name @local.reference
//! ")], locals::accepts)?;
//! let tree = grammar.parser().parse("file", "let n n global", 20)?;
//! let mut uses = locals::references(tree.root(), &rules);
//! let (name, definition) = uses.next().unwrap();
//! assert_eq!(name.span().start, 26);
//! assert_eq!(definition.unwrap().span().start, 24);
//! assert!(uses.next().unwrap().1.is_none());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use crate::{Selectors, SyntaxNode};
use alloc::{collections::BTreeMap, vec::Vec};

/// Role validator for [`Selectors::compile`].
#[must_use]
pub fn accepts(role: &str) -> bool {
    matches!(role, "local.scope" | "local.definition" | "local.reference")
}

/// Pair each reference with the innermost preceding definition, if any.
/// The root supplies an implicit outer scope. Start at the scope boundary
/// even when displaying only a viewport, so earlier definitions participate.
pub fn references<'t, 'g, 's>(
    root: SyntaxNode<'t, 'g, 's>,
    rules: &Selectors<'_>,
) -> impl Iterator<Item = (SyntaxNode<'t, 'g, 's>, Option<SyntaxNode<'t, 'g, 's>>)> {
    let mut scopes = Vec::new();
    scopes.push((root, BTreeMap::new()));
    rules.matches(root).filter_map(move |hit| {
        while scopes.len() > 1 && !scopes.last().unwrap().0.encloses(hit.node) {
            scopes.pop();
        }
        match hit.role {
            "local.scope" => scopes.push((hit.node, BTreeMap::new())),
            "local.definition" => {
                scopes
                    .last_mut()
                    .unwrap()
                    .1
                    .insert(hit.node.text(), hit.node);
            }
            "local.reference" => {
                let definition = scopes
                    .iter()
                    .rev()
                    .find_map(|(_, defs)| defs.get(hit.node.text()))
                    .copied();
                return Some((hit.node, definition));
            }
            _ => {}
        }
        None
    })
}
