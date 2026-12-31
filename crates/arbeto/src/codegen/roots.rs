//! Emit the entry switch once. All roots share the same direct functions,
//! continuation loop, syntax symbols and parser scratch buffers.

use super::*;

pub(super) fn variant(name: &str) -> Result<String, GenerateError> {
    let mut ident = String::new();
    for part in name.split(['-', '_']) {
        let mut chars = part.chars();
        if let Some(c) = chars.next() {
            ident.push(c.to_ascii_uppercase());
            ident.extend(chars);
        }
    }
    if !ident.starts_with(|c: char| c.is_ascii_alphabetic())
        || !ident.bytes().all(|b| b.is_ascii_alphanumeric())
        || ident == "Self"
    {
        return Err(unsupported(name, "invalid Rust variant name"));
    }
    Ok(ident)
}

pub(super) fn call(rule: &Rule<'_, '_>, stack: &str, shared: bool) -> String {
    if let Some(entry) = rule.entry {
        let branch = rule.opening == RuleShape::Node;
        alloc::format!("s.drive::<{branch}, {shared}>({stack}, {entry}, true, resume)")
    } else {
        alloc::format!("rule_{}(s, true)", rule.key)
    }
}

pub(super) fn emit(
    output: &mut String,
    rules: &Rules<'_, '_>,
    entries: &[Key],
    resumable: bool,
    shared: bool,
) -> Result<(), GenerateError> {
    if entries.is_empty() {
        return Err(GenerateError::EmptyRoots);
    }
    let mut variants = BTreeMap::new();
    let mut names = String::new();
    let mut skips = String::new();
    let mut calls = String::new();
    output.push_str(
        r#"
/// Entry rule for a complete region or prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code, clippy::enum_variant_names, reason = "variant names follow the entry rules")]
pub enum Root {
"#,
    );
    for key in entries {
        let rule = &rules[key];
        let name = rule.target.rule.name;
        let ident = variant(name)?;
        if let Some(first) = variants.insert(ident.clone(), name) {
            return Err(GenerateError::NameConflict {
                first: first.into(),
                second: name.into(),
            });
        }
        writeln!(output, "    /// Grammar rule `{name}`.\n    {ident},").unwrap();
        writeln!(names, "            Self::{ident} => {name:?},").unwrap();
        let skip = if rule.skip { "skip(_s)" } else { "Ok(())" };
        writeln!(skips, "            Self::{ident} => {skip},").unwrap();
        let start = call(rule, "stack", shared);
        writeln!(calls, "            Self::{ident} => {start},").unwrap();
    }
    let stack = if resumable {
        alloc::format!(", stack: &mut ::arbeto::__generated::Stack<{shared}>")
    } else {
        String::new()
    };
    writeln!(
        output,
        r#"}}
impl Root {{
    /// Grammar spelling for runtime diagnostics.
    #[allow(dead_code, reason = "diagnostics are optional")]
    pub const fn name(self) -> &'static str {{
        match self {{
{names}        }}
    }}

    fn skip<'s, R: Output<'s>>(self, _s: &mut State<'_, 's, R>) -> Step<R::Error> {{
        match self {{
{skips}        }}
    }}

    fn start<'s, R: Output<'s>>(self, s: &mut State<'_, 's, R>{stack}) -> Step<R::Error> {{
        match self {{
{calls}        }}
    }}
}}"#
    )
    .unwrap();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_entry_sets_fail_before_emitting_rust() {
        let grammar = Grammar::compile(
            "
            rule stmt-list = [a]
            rule stmt_list = [b]
            rule self = [c]
        ",
        )
        .unwrap();
        assert_eq!(parser_roots(&grammar, &[]), Err(GenerateError::EmptyRoots));
        assert_eq!(
            parser_roots(&grammar, &["stmt-list", "absent"]),
            Err(GenerateError::UnknownRoot("absent".into()))
        );
        for other in ["stmt_list", "stmt-list"] {
            assert_eq!(
                parser_roots(&grammar, &["stmt-list", other]),
                Err(GenerateError::NameConflict {
                    first: "stmt-list".into(),
                    second: other.into()
                })
            );
        }
        assert!(parser_roots(&grammar, &["self"]).is_err());
    }
}
