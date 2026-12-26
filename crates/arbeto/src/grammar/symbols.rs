//! Spelling for syntax that can outlive the grammar that produced it.
//! Declaration IDs index the first part directly. The rest holds terminals,
//! labels and bindings in sorted order.

use super::Grammar;
use super::program::{Op, Terminal};
#[cfg(not(target_has_atomic = "ptr"))]
pub(crate) use alloc::rc::Rc as Shared;
#[cfg(target_has_atomic = "ptr")]
pub(crate) use alloc::sync::Arc as Shared;
use alloc::vec::Vec;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Symbols<'g> {
    pub names: Vec<&'g str>,
    pub kinds: Vec<crate::SyntaxKind<'g>>,
    lookup: Vec<usize>,
    // Dense terminal IDs span all layers. Resolve their roles and spellings once.
    pub terminals: Vec<(Kind, usize)>,
    pub declarations: usize,
}

impl<'g> Symbols<'g> {
    #[inline]
    pub fn find(&self, value: &str) -> Option<usize> {
        let slot = self.lookup[super::bucket(value, self.lookup.len())];
        if self.names.get(slot) == Some(&value) {
            return Some(slot);
        }
        self.names[self.declarations..]
            .binary_search(&value)
            .ok()
            .map(|i| i + self.declarations)
    }

    #[cfg(feature = "codegen")]
    pub fn id(&self, value: &str) -> usize {
        self.find(value).expect("linked spelling")
    }

    pub fn new(
        grammar: &Grammar<'g>,
        code: &[Op<'g>],
        terms: &[(Terminal<'g>, Option<crate::class::Class>)],
    ) -> Self {
        let mut names = Vec::new();
        let parent = grammar.parent().map(|g| &g.program.symbols);
        if let Some(parent) = parent {
            names.extend_from_slice(&parent.names[..parent.declarations]);
        }
        names.extend(grammar.direct_rules().iter().map(|r| r.name));
        let declarations = names.len();
        if let Some(parent) = parent {
            names.extend_from_slice(&parent.names[parent.declarations..]);
        }
        names.extend(["comment", "whitespace"]);
        for op in code {
            if let Op::Bind(name) | Op::Label(name) = *op {
                names.push(name);
            }
        }
        let spellings = terms.iter().map(|&(term, _)| match term {
            Terminal::Literal(v) | Terminal::Caseless(v) => (Kind::Literal, v),
            Terminal::Class(v) => (Kind::Class, v),
            Terminal::Until(v) => (Kind::Opaque, v),
        });
        names.extend(spellings.clone().map(|(_, text)| text));
        names[declarations..].sort_unstable();
        let mut end = declarations;
        for i in declarations..names.len() {
            if end == declarations || names[i] != names[end - 1] {
                names[end] = names[i];
                end += 1;
            }
        }
        names.truncate(end);
        let slots = (2 * (names.len() - declarations)).next_power_of_two();
        let mut lookup = alloc::vec![usize::MAX; slots];
        for (id, value) in names.iter().enumerate().skip(declarations) {
            lookup[super::bucket(value, slots)] = id;
        }
        names.shrink_to_fit();
        let kinds = (0..=names.len())
            .flat_map(|i| row(&names, declarations, i))
            .collect();
        let mut symbols = Self {
            terminals: Vec::with_capacity(parent.map_or(0, |p| p.terminals.len()) + terms.len()),
            kinds,
            names,
            lookup,
            declarations,
        };
        if let Some(parent) = parent {
            for &(kind, old) in &parent.terminals {
                symbols.terminals.push((
                    kind,
                    symbols.find(parent.names[old]).expect("inherited terminal"),
                ));
            }
        }
        for (kind, value) in spellings {
            symbols
                .terminals
                .push((kind, symbols.find(value).expect("terminal spelling")));
        }
        symbols
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Rule,
    Token,
    CustomTrivia,
    Region,
    Literal,
    Class,
    Opaque,
    Trivia,
    Error,
}

impl Kind {
    #[inline]
    pub(crate) fn slot(self, name: usize, names: usize) -> usize {
        // Column order is defined by row below.
        match self {
            Kind::Rule | Kind::Literal => 3 * name,
            Kind::Token | Kind::Class => 3 * name + 1,
            Kind::CustomTrivia | Kind::Opaque => 3 * name + 2,
            Kind::Region => 3 * names,
            Kind::Trivia => 3 * names + 1,
            Kind::Error => 3 * names + 2,
        }
    }
}

// A declaration can be visible as a rule, a token or a trivia piece.
// The same text can also serve as different terminal kinds. Materialize
// the three roles together so a cursor needs only one indexed load.
// The final row covers the kinds without a grammar spelling.
pub(crate) const fn row<'g>(
    names: &[&'g str],
    declarations: usize,
    i: usize,
) -> [crate::SyntaxKind<'g>; 3] {
    use crate::SyntaxKind::*;
    if i == names.len() {
        return [Region, Trivia { rule: None }, RecoveryError];
    }
    let text = names[i];
    if i < declarations {
        [
            Rule { name: text },
            Token { name: text },
            Trivia { rule: Some(text) },
        ]
    } else {
        [
            Literal { value: text },
            CharacterClass { value: text },
            OpaqueRegion { delimiter: text },
        ]
    }
}
