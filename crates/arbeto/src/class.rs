//! Shared character-class scanner for grammar validation and matching.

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

pub(crate) fn ascii_mask(class: &str) -> u128 {
    let mut bits = 0;
    for b in 0..=127u8 {
        if character_class_contains(class, char::from(b)) {
            bits |= 1 << b;
        }
    }
    bits
}

pub(crate) fn character_class_contains(class: &str, ch: char) -> bool {
    let (negated, body) = match class.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, class),
    };
    let mut chars = body.chars();
    while let Some(item) = atom(&mut chars) {
        let matched = match item {
            Atom::Escaped(escape) => escape_matches(escape, ch),
            Atom::Scalar(start) => {
                let mut lookahead = chars.clone();
                if lookahead.next() == Some('-')
                    && let Some(Atom::Scalar(end)) = atom(&mut lookahead)
                {
                    chars = lookahead;
                    (start..=end).contains(&ch)
                } else {
                    start == ch
                }
            }
        };
        if matched {
            return !negated;
        }
    }
    negated
}

fn escape_matches(escape: char, ch: char) -> bool {
    match escape {
        'd' => ch.is_ascii_digit(),
        'D' => !ch.is_ascii_digit(),
        'w' => ch == '_' || ch.is_ascii_alphanumeric(),
        'W' => !(ch == '_' || ch.is_ascii_alphanumeric()),
        's' => matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c'),
        'S' => !matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c'),
        'n' => ch == '\n',
        'r' => ch == '\r',
        't' => ch == '\t',
        other => ch == other,
    }
}
