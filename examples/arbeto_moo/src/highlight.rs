//! Assign scopes to syntax tokens in source order without building a tree.

use std::fmt::Write;

use arbeto::{Grammar, SyntaxEvent};

use crate::{Rules, invalid_verb};

/// Each selected token gets a half-open byte range, scope and escaped spelling.
pub(super) fn highlight(
    grammar: &Grammar<'_>,
    rules: &Rules,
    source: &str,
) -> Result<String, String> {
    let mut output = String::new();
    // A binding belongs to the parent that matched the token. Keep that
    // context even when the same spelling has a different scope elsewhere.
    let mut parents = Vec::new();
    grammar
        .parser()
        .visit("verb", source, 0, |event| match event {
            SyntaxEvent::Start(parent) => parents.push(parent),
            SyntaxEvent::Finish => {
                parents.pop();
            }
            SyntaxEvent::Token(token) => {
                let parent = *parents.last().expect("tokens belong to a region");
                if let Some(scope) = rules.child(parent, token) {
                    let span = token.span;
                    writeln!(
                        output,
                        "{}..{} {scope} {:?}",
                        span.start, span.end, token.text
                    )
                    .unwrap();
                }
            }
        })
        .map_err(|error| invalid_verb(grammar, source, error.span.start))?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(dialect: Option<&str>, source: &str) -> String {
        let grammar = crate::dialect(dialect);
        let rules = crate::highlight_rules(&grammar).unwrap();
        highlight(&grammar, &rules, source).unwrap()
    }

    #[test]
    fn byte_ranges_include_original_spelling_and_escape_line_breaks() {
        assert_eq!(
            scopes(None, "/*π\n*/ ReTuRn \"☀\";"),
            "0..7 comment \"/*π\\n*/\"\n\
             8..14 keyword.control \"ReTuRn\"\n\
             15..20 string \"\\\"☀\\\"\"\n"
        );
    }

    #[test]
    fn toaststunt_distinguishes_identical_operator_spellings() {
        let result = scopes(Some("--toaststunt"), "return a[^] ^ -b - ~c;");
        assert!(result.contains("9..10 constant.index \"^\""));
        assert!(result.contains("12..13 operator.infix \"^\""));
        assert!(result.contains("14..15 operator.prefix \"-\""));
        assert!(result.contains("17..18 operator.infix \"-\""));
        assert!(result.contains("19..20 operator.prefix \"~\""));
    }

    #[test]
    fn only_the_winning_moor_declaration_marks_a_keyword() {
        let result = scopes(Some("--moor"), "let x = 1; let = x;");
        assert!(result.contains("0..3 keyword.declaration \"let\""));
        assert!(result.contains("11..14 identifier \"let\""));
    }

    #[test]
    fn paired_loop_bindings_override_the_identifier_scope_locally() {
        for dialect in ["--moor", "--toaststunt"] {
            let result = scopes(Some(dialect), "for v, k in (m) return k; endfor");
            assert!(result.contains("4..5 variable.value \"v\""));
            assert!(result.contains("7..8 variable.key \"k\""));
            assert!(result.contains("23..24 identifier \"k\""));
            let map = scopes(Some(dialect), "return [a->b];");
            assert!(map.contains("9..11 operator.map \"->\""));
        }
    }

    #[test]
    fn malformed_verbs_do_not_return_partial_highlights() {
        let grammar = crate::dialect(None);
        let rules = crate::highlight_rules(&grammar).unwrap();
        assert_eq!(
            highlight(&grammar, &rules, "x = 1;\nreturn +;").unwrap_err(),
            "2:8: invalid verb"
        );
    }
}
