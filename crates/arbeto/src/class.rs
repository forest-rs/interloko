//! Shared character-class scanner for grammar validation and matching.

use alloc::{boxed::Box, vec::Vec};
use core::str::Chars;

enum Atom {
    Scalar(char),
    Escaped(char),
}

// Only scalar atoms form range endpoints. Keep shorthands and escaped
// punctuation independent, so e.g. \d and \- retain their original meanings.
fn atom(chars: &mut Chars<'_>) -> Option<Atom> {
    let ch = chars.next()?;
    if ch != '\\' || chars.as_str().is_empty() {
        return Some(Atom::Scalar(ch));
    }
    let escape = chars.next()?;
    if escape != 'u' || !chars.as_str().starts_with('{') {
        return Some(Atom::Escaped(escape));
    }
    let (digits, rest) = chars.as_str()[1..].split_once('}')?;
    if !(1..=6).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    *chars = rest.chars();
    char::from_u32(value).map(Atom::Scalar)
}

pub(crate) fn valid_class(class: &str) -> bool {
    let mut chars = class.chars();
    while !chars.as_str().is_empty() {
        if atom(&mut chars).is_none() {
            return false;
        }
    }
    true
}

/// ASCII membership is one bit test. Only ranges reaching beyond ASCII
/// need storage, even for negated classes like `[^"]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Class {
    ascii: u128,
    unicode: Box<[(char, char)]>,
    negated: bool,
}

impl Class {
    pub(crate) fn new(class: &str) -> Self {
        let mut unicode = Vec::new();
        let ascii = compile(class, |start, end| unicode.push((start, end)));
        // Identifier classes often explicitly include every non-ASCII
        // scalar. Fold that range into the default so runs can scan bytes,
        // just as they do for a negated ASCII class. ASCII is already final.
        let all = unicode
            .iter()
            .any(|&(lo, hi)| lo <= '\u{80}' && hi == char::MAX);
        if all {
            unicode.clear();
        }
        Self {
            ascii,
            unicode: unicode.into_boxed_slice(),
            negated: class.starts_with('^') != all,
        }
    }

    #[inline]
    pub(crate) fn view(&self) -> ClassRef<'_> {
        ClassRef {
            ascii: self.ascii,
            unicode: &self.unicode,
            negated: self.negated,
        }
    }

    #[inline]
    pub(crate) fn prefix_len(&self, source: &str) -> usize {
        self.view().prefix_len(source)
    }

    #[inline]
    pub(crate) fn contains(&self, ch: char) -> bool {
        self.view().contains(ch)
    }
}

/// The same matcher can read either the grammar's ranges or generated constants.
pub(crate) struct ClassRef<'a> {
    pub(crate) ascii: u128,
    pub(crate) unicode: &'a [(char, char)],
    pub(crate) negated: bool,
}

impl ClassRef<'_> {
    /// When every non-ASCII scalar has the same answer we can test
    /// bytes directly. All bytes of a UTF-8 scalar then pass or stop
    /// together, so the returned position is still a character boundary.
    #[inline]
    pub(crate) fn prefix_len(&self, source: &str) -> usize {
        if self.unicode.is_empty() {
            return self.byte_prefix(source.as_bytes(), |b| {
                if b.is_ascii() {
                    self.ascii & (1 << b) != 0
                } else {
                    self.negated
                }
            });
        }
        source
            .char_indices()
            .find(|&(_, ch)| !self.contains(ch))
            .map_or(source.len(), |(i, _)| i)
    }

    // The generated matcher supplies a constant table where the interpreter
    // uses the class mask. Both must accept every non-ASCII byte or none.
    #[inline]
    pub(crate) fn byte_prefix(&self, bytes: &[u8], accepts: impl Fn(u8) -> bool) -> usize {
        let count = |s: &[u8]| s.iter().take_while(|&&b| accepts(b)).count();
        const HEAD: usize = 8;
        if !self.negated || bytes.len() < HEAD + BLOCK {
            return count(bytes);
        }
        // Let short keys and empty runs finish before setting up a block scan.
        let head = count(&bytes[..HEAD]);
        if head != HEAD {
            return head;
        }
        let skipped = HEAD + plain_blocks(&bytes[HEAD..], self.ascii);
        skipped + count(&bytes[skipped..])
    }

    #[inline]
    pub(crate) fn contains(&self, ch: char) -> bool {
        if ch.is_ascii() {
            self.ascii & (1 << ch as u8) != 0
        } else {
            self.negated != self.unicode.iter().any(|&(lo, hi)| lo <= ch && ch <= hi)
        }
    }
}

const BLOCK: usize = 16;

// A quoted string often excludes controls, a delimiter and an escape.
// Skip only complete blocks known to match. The caller resumes its exact
// byte scan at any possible stop, including controls the class accepts.
fn plain_blocks(bytes: &[u8], ascii: u128) -> usize {
    let stops = !ascii & !mask(0, 31);
    let (a, b) = match stops.count_ones() {
        0 => (0, 0),
        1 | 2 => (
            stops.trailing_zeros() as u8,
            127 - stops.leading_zeros() as u8,
        ),
        _ => return 0,
    };
    let mut n = 0;
    for block in bytes.as_chunks::<BLOCK>().0 {
        // XOR is zero exactly at a delimiter. Minima let the compiler
        // check all lanes together without target-specific intrinsics.
        let mut low = u8::MAX;
        let mut xor = u8::MAX;
        for &ch in block {
            low = low.min(ch);
            xor = xor.min((ch ^ a).min(ch ^ b));
        }
        if low < 32 || xor == 0 {
            break;
        }
        n += BLOCK;
    }
    n
}

pub(crate) fn ascii_mask(class: &str) -> u128 {
    compile(class, |_, _| {})
}

const fn mask(lo: u8, hi: u8) -> u128 {
    (u128::MAX << lo) & (u128::MAX >> (127 - hi))
}

// Prediction and matching must agree. Build the mask without allocating
// when only the possible leading bytes are needed.
fn compile(class: &str, mut unicode: impl FnMut(char, char)) -> u128 {
    const DIGITS: u128 = mask(b'0', b'9');
    const WORD: u128 = DIGITS | mask(b'A', b'Z') | mask(b'a', b'z') | (1 << b'_');
    const SPACE: u128 = (1 << b' ') | mask(9, 10) | mask(12, 13);
    let mut bits = 0;
    let mut chars = class.strip_prefix('^').unwrap_or(class).chars();
    while let Some(item) = atom(&mut chars) {
        let (start, end) = match item {
            Atom::Escaped(c @ ('d' | 'D' | 'w' | 'W' | 's' | 'S')) => {
                let set = match c {
                    'd' | 'D' => DIGITS,
                    'w' | 'W' => WORD,
                    _ => SPACE,
                };
                if c.is_ascii_uppercase() {
                    bits |= !set;
                    unicode('\u{80}', char::MAX);
                } else {
                    bits |= set;
                }
                continue;
            }
            Atom::Escaped(c) => {
                let ch = match c {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    _ => c,
                };
                (ch, ch)
            }
            Atom::Scalar(start) => {
                let mut lookahead = chars.clone();
                if lookahead.next() == Some('-')
                    && let Some(Atom::Scalar(end)) = atom(&mut lookahead)
                {
                    chars = lookahead;
                    (start, end)
                } else {
                    (start, start)
                }
            }
        };
        if start.is_ascii() {
            bits |= mask(start as u8, end.min('\x7f') as u8);
        }
        if !end.is_ascii() {
            unicode(start, end);
        }
    }
    if class.starts_with('^') { !bits } else { bits }
}

#[cfg(test)]
pub(crate) fn character_class_contains(class: &str, ch: char) -> bool {
    Class::new(class).contains(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_scan_agrees_with_scalar_membership_at_every_stop_position() {
        for pattern in [
            r"^\r\n",
            r#"^""#,
            r#"^"\\\r\n"#,
            r#"^"\\\u{0}-\u{1f}"#,
            r"^!@#",
            r"^λ",
            r"^\u{20}\u{7f}",
        ] {
            let class = Class::new(pattern);
            for n in 0..=48 {
                // Split a multibyte scalar at both the short prefix and block edges.
                let mut text = "x".repeat(n);
                text.push_str("λ🦀");
                let end = text.len();
                for byte in 0..=127u8 {
                    text.truncate(end);
                    text.push(char::from(byte));
                    text.push_str("abcdefghijklmnopqrstuvwxyz🦀");
                    let expected = text
                        .char_indices()
                        .find(|&(_, c)| !class.contains(c))
                        .map_or(text.len(), |(i, _)| i);
                    assert_eq!(
                        class.prefix_len(&text),
                        expected,
                        "{pattern} {byte} at {end}"
                    );
                }
            }
        }
    }

    #[test]
    fn uniform_non_ascii_membership_needs_no_scalar_scan() {
        let word = Class::new(r"a-zλ\u{80}-\u{10ffff}");
        let other = Class::new(r"^a-zλ\u{80}-\u{10ffff}");
        assert!(word.view().unicode.is_empty());
        assert!(other.view().unicode.is_empty());
        assert_eq!(word.prefix_len("aλ🦀1"), "aλ🦀".len());
        assert_eq!(other.prefix_len("1λ🦀a"), 1);
        assert_eq!(Class::new(r"\D").prefix_len("é3"), 2);
        assert_eq!(Class::new(r"^\D").prefix_len("3é"), 1);
    }

    #[test]
    fn whitespace_shorthand_keeps_its_grammar_specific_set() {
        let space = Class::new(r"\s");
        let other = Class::new(r"\S");
        for c in (0..=127u8).map(char::from).chain(['\u{a0}', '\u{2003}']) {
            assert_eq!(space.contains(c), c.is_ascii_whitespace());
            assert_ne!(space.contains(c), other.contains(c));
        }
    }

    #[test]
    fn compiled_classes_cover_ascii_boundaries_and_unicode_complements() {
        for (text, expected) in [
            (r"a-\u{3bb}", ('a'..='λ')),
            (r"\u{0}-\u{10ffff}", ('\0'..=char::MAX)),
            ("λ-ω", ('λ'..='ω')),
        ] {
            let class = Class::new(text);
            let inverse = Class::new(&alloc::format!("^{text}"));
            for c in
                (0..=127u8)
                    .map(char::from)
                    .chain(['\u{80}', 'é', 'λ', 'π', 'ω', '🦀', char::MAX])
            {
                assert_eq!(class.contains(c), expected.contains(&c));
                assert_ne!(class.contains(c), inverse.contains(c));
            }
        }
        let text = "aλ🦀b";
        for (class, prefix) in [("a-z", "a"), ("^b", "aλ🦀"), ("aλ", "aλ"), ("^λ", "a")] {
            assert_eq!(Class::new(class).prefix_len(text), prefix.len());
        }
        assert!(Class::new(r"\W").contains('λ'));
        assert!(!Class::new(r"^\D").contains('🦀'));
    }
}
