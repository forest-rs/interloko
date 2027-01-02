//! A tree keeps its grammar's spellings, independent of the parser. Wide
//! identities and repairs from temporary layers retain their exact metadata.

use super::*;
pub(super) use crate::grammar::symbols::Kind;
use crate::grammar::symbols::{Shared, Symbols};
use crate::{AlternativeId, DeclarationId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Detail<'g> {
    pub kind: SyntaxKind<'g>,
    pub origin: Option<AlternativeId>,
    pub alternative_name: Option<&'g str>,
    pub binding_name: Option<&'g str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Code {
    Entry {
        kind: Kind,
        // Index into the grammar's three-column SyntaxKind table.
        slot: u32,
        branch: u32,
        // Optional spelling IDs are one-based. Zero means absent.
        label: u16,
        binding: u16,
    },
    Other(usize),
    // Temporary editing layers already retain their own spellings.
    Repair(usize),
}

#[derive(Clone)]
enum Names<'g> {
    Runtime(Shared<Symbols<'g>>),
    #[cfg(feature = "generated")]
    Static(&'static [&'static str], &'static [SyntaxKind<'static>]),
}

#[derive(Clone)]
pub(super) struct Table<'g> {
    names: Names<'g>,
    other: Vec<Detail<'g>>,
}

impl core::fmt::Debug for Table<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Table")
            .field("spellings", &self.names().len())
            .field("other", &self.other)
            .finish_non_exhaustive()
    }
}

impl<'g> Table<'g> {
    pub fn new(symbols: &Shared<Symbols<'g>>) -> Self {
        Self {
            names: Names::Runtime(symbols.clone()),
            other: Vec::new(),
        }
    }

    #[cfg(feature = "generated")]
    pub fn fixed(names: &'static [&'static str], kinds: &'static [SyntaxKind<'static>]) -> Self {
        Self {
            names: Names::Static(names, kinds),
            other: Vec::new(),
        }
    }

    #[inline]
    fn names(&self) -> &[&'g str] {
        match &self.names {
            Names::Runtime(symbols) => &symbols.names,
            #[cfg(feature = "generated")]
            Names::Static(names, _) => names,
        }
    }

    #[inline]
    fn kinds(&self) -> &[SyntaxKind<'g>] {
        match &self.names {
            Names::Runtime(symbols) => &symbols.kinds,
            #[cfg(feature = "generated")]
            Names::Static(_, kinds) => kinds,
        }
    }

    fn runtime(&self) -> &Symbols<'g> {
        match &self.names {
            Names::Runtime(symbols) => symbols,
            #[cfg(feature = "generated")]
            Names::Static(..) => unreachable!("generated code supplies IDs directly"),
        }
    }

    fn short(&self, text: Option<&str>) -> Option<u16> {
        match text {
            None => Some(0),
            Some(s) => u16::try_from(1 + self.runtime().find(s)?).ok(),
        }
    }

    #[inline]
    fn compact(&self, detail: Detail<'g>) -> Option<Code> {
        use SyntaxKind::*;
        let (kind, name) = match detail.kind {
            Rule { .. } => (Kind::Rule, detail.origin?.declaration.index()),
            Token { .. } => (Kind::Token, detail.origin?.declaration.index()),
            Trivia { rule: Some(_) } => (Kind::CustomTrivia, detail.origin?.declaration.index()),
            Trivia { rule: None } => (Kind::Trivia, 0),
            Region => (Kind::Region, 0),
            Literal { value } => (Kind::Literal, self.runtime().find(value)?),
            CharacterClass { value } => (Kind::Class, self.runtime().find(value)?),
            OpaqueRegion { delimiter } => (Kind::Opaque, self.runtime().find(delimiter)?),
            RecoveryError if detail.origin.is_none() => (Kind::Error, 0),
            RecoveryError | Missing { .. } => return None,
        };
        self.pack(
            kind,
            name,
            detail.origin.map_or(0, |i| i.index),
            detail.alternative_name,
            detail.binding_name,
        )
    }

    #[inline]
    pub fn encode(&mut self, detail: Detail<'g>) -> Code {
        self.compact(detail).unwrap_or_else(|| self.keep(detail))
    }

    #[inline]
    pub fn matched(
        &self,
        decision: crate::matcher::Decision<'g>,
        binding: Option<&str>,
    ) -> Option<Code> {
        use crate::matcher::Decision;
        let (kind, name, branch, label) = match decision {
            Decision::Rule(id, label) => (Kind::Rule, id.declaration.index(), id.index, label),
            Decision::Token(id, label) => (Kind::Token, id.declaration.index(), id.index, label),
            Decision::Terminal(id) => {
                let (kind, name) = self.runtime().terminals[id.0];
                (kind, name, 0, None)
            }
            _ => return None,
        };
        self.pack(kind, name, branch, label, binding)
    }

    #[inline]
    fn pack(
        &self,
        kind: Kind,
        name: usize,
        branch: usize,
        label: Option<&str>,
        binding: Option<&str>,
    ) -> Option<Code> {
        Some(Code::Entry {
            kind,
            slot: u32::try_from(kind.slot(name, self.names().len())).ok()?,
            branch: u32::try_from(branch).ok()?,
            label: self.short(label)?,
            binding: self.short(binding)?,
        })
    }

    pub fn has_other(&self) -> bool {
        !self.other.is_empty()
    }

    #[cold]
    pub fn keep(&mut self, detail: Detail<'g>) -> Code {
        let id = self.other.len();
        self.other.push(detail);
        Code::Other(id)
    }

    pub fn repair(&mut self, detail: Detail<'g>) -> Code {
        let id = self.other.len();
        self.other.push(detail);
        Code::Repair(id)
    }

    pub fn view(&self) -> View<'_, 'g> {
        View {
            table: self,
            kinds: self.kinds(),
        }
    }

    pub fn decode(&self, code: Code) -> Detail<'g> {
        self.view().decode(code)
    }
}

// Resolve the runtime or generated kind slice once when taking a root
// cursor. Only labels, bindings and exceptional entries need the owner.
#[derive(Clone, Copy)]
pub(super) struct View<'a, 'g> {
    table: &'a Table<'g>,
    kinds: &'a [SyntaxKind<'g>],
}

impl<'g> View<'_, 'g> {
    #[inline]
    pub fn is_recovered(&self, code: Code) -> bool {
        match code {
            Code::Entry { kind, .. } => kind == Kind::Error,
            Code::Other(i) | Code::Repair(i) => matches!(
                self.table.other[i].kind,
                SyntaxKind::Missing { .. } | SyntaxKind::RecoveryError
            ),
        }
    }

    #[inline]
    pub fn rule(&self, code: Code) -> Option<&'g str> {
        match code {
            Code::Entry {
                kind: Kind::Rule | Kind::Token,
                slot,
                ..
            } => self.kinds[slot as usize].name(),
            Code::Entry { .. } => None,
            Code::Other(i) | Code::Repair(i) => self.table.other[i].kind.name(),
        }
    }

    #[inline]
    pub fn binding(&self, code: Code) -> Option<&'g str> {
        match code {
            Code::Entry { binding, .. } => binding
                .checked_sub(1)
                .map(|n| self.table.names()[n as usize]),
            Code::Other(i) | Code::Repair(i) => self.table.other[i].binding_name,
        }
    }

    #[inline]
    pub fn decode(&self, code: Code) -> Detail<'g> {
        let (kind, slot, branch, label, binding) = match code {
            Code::Other(i) | Code::Repair(i) => return self.table.other[i],
            Code::Entry {
                kind,
                slot,
                branch,
                label,
                binding,
            } => (kind, slot as usize, branch as usize, label, binding),
        };
        let text = |n: u16| n.checked_sub(1).map(|i| self.table.names()[i as usize]);
        let origin = matches!(kind, Kind::Rule | Kind::Token | Kind::CustomTrivia).then_some(
            AlternativeId {
                declaration: DeclarationId(slot / 3),
                index: branch,
            },
        );
        let kind = self.kinds[slot];
        Detail {
            kind,
            origin,
            alternative_name: text(label),
            binding_name: text(binding),
        }
    }
}

#[cfg(feature = "generated")]
impl Default for Table<'static> {
    fn default() -> Self {
        Self::fixed(&[], &[])
    }
}

#[cfg(feature = "generated")]
impl Table<'static> {
    #[inline]
    pub fn fixed_code(
        &mut self,
        kind: Kind,
        name: usize,
        branch: usize,
        label: Option<usize>,
    ) -> Code {
        if let (Ok(slot), Ok(branch), Ok(label)) = (
            u32::try_from(kind.slot(name, self.names().len())),
            u32::try_from(branch),
            u16::try_from(label.map_or(0, |i| i + 1)),
        ) {
            Code::Entry {
                kind,
                slot,
                branch,
                label,
                binding: 0,
            }
        } else {
            self.wide(kind, name, branch, label)
        }
    }

    #[cold]
    fn wide(&mut self, kind: Kind, name: usize, branch: usize, label: Option<usize>) -> Code {
        let names = self.names();
        let origin = matches!(kind, Kind::Rule | Kind::Token | Kind::CustomTrivia).then_some(
            AlternativeId {
                declaration: DeclarationId(name),
                index: branch,
            },
        );
        let kind = self.kinds()[kind.slot(name, names.len())];
        self.keep(Detail {
            kind,
            origin,
            alternative_name: label.map(|i| names[i]),
            binding_name: None,
        })
    }

    pub fn bind(&mut self, code: &mut Code, value: Option<usize>) {
        if let Code::Entry { binding, .. } = code
            && let Ok(id) = u16::try_from(value.map_or(0, |i| i + 1))
        {
            *binding = id;
        } else {
            let mut detail = self.decode(*code);
            detail.binding_name = value.map(|i| self.names()[i]);
            *code = self.keep(detail);
        }
    }
}

#[cfg(feature = "generated")]
impl Code {
    pub fn marker(self) -> bool {
        matches!(
            self,
            Self::Entry {
                kind: Kind::Region,
                ..
            }
        )
    }

    pub fn trivia(self, table: &Table<'_>) -> bool {
        match self {
            Self::Entry { kind, .. } => matches!(kind, Kind::Trivia | Kind::CustomTrivia),
            Self::Other(i) | Self::Repair(i) => {
                matches!(table.other[i].kind, SyntaxKind::Trivia { .. })
            }
        }
    }

    pub fn unbound(self, table: &Table<'_>) -> bool {
        match self {
            Self::Entry { binding, .. } => binding == 0,
            Self::Other(i) | Self::Repair(i) => table.other[i].binding_name.is_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_codes_leave_room_for_native_widths() {
        assert!(size_of::<Code>() <= 16);
        assert!(size_of::<Entry>() <= 16 + 2 * size_of::<usize>());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn wide_alternative_preserves_its_origin() {
        let grammar = Grammar::compile("rule root = `x` #ok").unwrap();
        let mut table = Table::new(grammar.symbols());
        let detail = Detail {
            kind: SyntaxKind::Rule { name: "root" },
            origin: Some(AlternativeId {
                declaration: DeclarationId(0),
                index: usize::MAX,
            }),
            alternative_name: Some("ok"),
            binding_name: None,
        };
        let code = table.encode(detail);
        assert!(matches!(code, Code::Other(_)));
        assert_eq!(table.decode(code), detail);
        #[cfg(feature = "generated")]
        {
            let label = grammar.symbols().find("ok");
            let code = table.fixed_code(Kind::Rule, 0, usize::MAX, label);
            assert_eq!(table.decode(code), detail);
        }
    }

    #[cfg(feature = "generated")]
    #[test]
    fn wide_binding_survives_rebinding() {
        static NAMES: [&str; 65536] = ["capture"; 65536];
        let mut table = Table::fixed(&NAMES, &[SyntaxKind::Literal { value: "capture" }]);
        let mut code = table.fixed_code(Kind::Literal, 0, 0, None);
        table.bind(&mut code, Some(65535));
        assert_eq!(table.view().binding(code), Some("capture"));
        table.bind(&mut code, None);
        assert_eq!(table.view().binding(code), None);
        assert_eq!(
            table.decode(code).kind,
            SyntaxKind::Literal { value: "capture" }
        );
    }
}
