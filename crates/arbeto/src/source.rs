//! Grammar source, rule expression, and action descriptor parsers.
//!
//! This module owns [`GrammarSourceHeader`], [`ParsedGrammarSource`],
//! [`parse_grammar_source`], [`parse_rule_expression`],
//! [`parse_grammar_action`], and [`parse_grammar_action_with_bindings`].

mod locations;
use locations::fragment_span;

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::Span;
use crate::error::{GrammarSourceDiagnostic, GrammarSourceDiagnosticCode};
use crate::expr::{
    GrammarAction, GrammarActionArg, GrammarActionTerm, RuleExpression, TransformOutput,
};
use crate::grammar::{
    RuleAnnotation, RuleDefinitionKind, RuleShape, SourceAuthoredRule, TriviaMode,
};

/// Header information captured from the leading `grammar ...` line.
///
/// Empty when the source does not declare a `grammar` header. The
/// `extends` field is populated when the header carries the
/// `extends OTHER-NAME` clause: `grammar X extends Y`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GrammarSourceHeader<'g> {
    /// Declared grammar name (the `X` in `grammar X`). `None` when the
    /// source has no `grammar` header.
    pub name: Option<&'g str>,
    /// Optional parent grammar name (the `Y` in `grammar X extends Y`).
    pub extends: Option<&'g str>,
}

/// Source declarations and diagnostics for inspection, editing or compilation.
///
/// Construct programmatic grammars with `Self { rules, ..Default::default() }`.
/// Pass the result to [`crate::Grammar::from_source`] for validation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[doc = ""]
#[doc = include_str!("../doc/grammar-source.md")]
pub struct ParsedGrammarSource<'g> {
    /// Captured `grammar` header.
    pub header: GrammarSourceHeader<'g>,
    /// Rules parsed from `rule ... = ...` lines.
    pub rules: Vec<SourceAuthoredRule<'g>>,
    /// Structural diagnostics from grammar-source parsing.
    pub diagnostics: Vec<GrammarSourceDiagnostic<'g>>,
}

impl<'g> From<ParsedGrammarSource<'g>> for Cow<'g, ParsedGrammarSource<'g>> {
    fn from(source: ParsedGrammarSource<'g>) -> Self {
        Self::Owned(source)
    }
}

impl<'g> From<&'g ParsedGrammarSource<'g>> for Cow<'g, ParsedGrammarSource<'g>> {
    fn from(source: &'g ParsedGrammarSource<'g>) -> Self {
        Self::Borrowed(source)
    }
}

// Borrow each declaration as a contiguous slice so names, literals and
// diagnostic spans still refer to the original source, including CRLF.
fn declarations(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    let mut lines = source
        .split_inclusive('\n')
        .filter_map(move |line| {
            let start = offset;
            offset += line.len();
            let text = line.trim();
            let indent = line.len() - line.trim_start().len();
            (!text.is_empty() && !text.starts_with("//")).then_some((start + indent, indent, text))
        })
        .peekable();
    core::iter::from_fn(move || {
        let (start, indent, line) = lines.next()?;
        let mut end = start + line.len();
        if line.starts_with("rule ") {
            while let Some((pos, _, next)) = lines.next_if(|&(_, depth, text)| {
                (depth > indent || text.starts_with('|') || text.starts_with("=>"))
                    && !text.starts_with('@')
                    && text != "end"
                    && !matches!(text.split_whitespace().next(), Some("rule" | "grammar"))
            }) {
                end = pos + next.len();
            }
        }
        Some((start, &source[start..end]))
    })
}

/// Parses grammar source and returns rules, diagnostics, and the
/// optional `grammar X extends Y` header.
///
/// Indent continuation lines further than the `rule` line. Alternatives
/// starting with `|` and actions starting with `=>` can also align with
/// `rule`. A new declaration, annotation or `end` always ends the rule.
/// Annotations may precede a rule on separate lines. Blank lines and
/// whole-line comments can separate annotations and alternatives. A
/// malformed rule consumes its annotations.
///
/// Diagnostics identify malformed lines. A duplicate declaration is
/// reported and skipped. Use [`crate::Grammar::compile`] to also check
/// references, parameter counts and inheritance before parsing input.
#[must_use]
pub fn parse_grammar_source(source: &str) -> ParsedGrammarSource<'_> {
    let mut rules = Vec::<SourceAuthoredRule<'_>>::new();
    let mut diagnostics = Vec::new();
    let mut header = GrammarSourceHeader::default();
    let mut leading_annotations = Vec::new();
    let mut annotation_span: Option<Span> = None;
    let mut leading_start = 0;
    for (trimmed_start, trimmed) in declarations(source) {
        let trimmed_span = Span::new(trimmed_start, trimmed_start + trimmed.len());
        if trimmed.starts_with('@') {
            for token in split_whitespace_top_level(trimmed) {
                if let Some(annotation) = parse_rule_annotation(token) {
                    leading_annotations.push(annotation);
                } else {
                    diagnostics.push(GrammarSourceDiagnostic::new(
                        trimmed_span,
                        GrammarSourceDiagnosticCode::UnknownRuleModifier,
                    ));
                    break;
                }
            }
            annotation_span =
                Some(annotation_span.map_or(trimmed_span, |span| span.cover(trimmed_span)));
            continue;
        }
        // Consume the block before any of the error exits below.
        let annotations = core::mem::take(&mut leading_annotations);
        let start = core::mem::replace(&mut leading_start, trimmed_span.end);
        if let Some(span) = annotation_span.take()
            && !trimmed.starts_with("rule ")
        {
            diagnostics.push(GrammarSourceDiagnostic::new(
                span,
                GrammarSourceDiagnosticCode::MissingAnnotatedRule,
            ));
        }
        if trimmed == "end" {
            continue;
        }
        let mut words = trimmed.split_whitespace();
        if words.next() == Some("grammar") {
            let declaration = match (words.next(), words.next(), words.next(), words.next()) {
                (Some(name), None, None, None) => Some((name, None)),
                (Some(name), Some("extends"), Some(parent), None) => Some((name, Some(parent))),
                _ => None,
            };
            if let Some((name, extends)) = declaration
                && header.name.is_none()
                && rules.is_empty()
            {
                header = GrammarSourceHeader {
                    name: Some(name),
                    extends,
                };
            } else {
                diagnostics.push(GrammarSourceDiagnostic::new(
                    trimmed_span,
                    GrammarSourceDiagnosticCode::InvalidHeader,
                ));
            }
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("rule ") else {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::MissingRuleKeyword,
            ));
            continue;
        };
        let Some((name, definition_kind, expression)) = split_rule_definition(rest) else {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::MissingEquals,
            ));
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::EmptyName,
            ));
            continue;
        }
        let Some((base_name, params, modifier_remainder)) = extract_rule_name_header(name) else {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::EmptyName,
            ));
            continue;
        };
        if params
            .iter()
            .enumerate()
            .any(|(i, param)| !valid_name(param) || params[..i].contains(param))
        {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::InvalidParameters,
            ));
            continue;
        }
        let Some(modifiers) = parse_rule_modifiers(modifier_remainder, annotations) else {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::UnknownRuleModifier,
            ));
            continue;
        };
        let name = base_name;
        if expression.trim().is_empty() {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::EmptyBody,
            ));
            continue;
        }
        if rules.iter().any(|rule| rule.name == name) {
            diagnostics.push(GrammarSourceDiagnostic::new(
                trimmed_span,
                GrammarSourceDiagnosticCode::DuplicateName,
            ));
            continue;
        }
        let parsed = if definition_kind == RuleDefinitionKind::Subtract {
            let names = split_top_level(expression, '|')
                .into_iter()
                .map(
                    |selector| match split_whitespace_top_level(selector).as_slice() {
                        [name] => *name,
                        _ => "",
                    },
                );
            if !names.clone().all(valid_name) {
                diagnostics.push(GrammarSourceDiagnostic::new(
                    trimmed_span,
                    GrammarSourceDiagnosticCode::InvalidSelector,
                ));
                continue;
            }
            RuleExpression::Choice(names.map(RuleExpression::rule).collect())
        } else {
            parse_rule_expression(expression)
        };
        if let Some(error) = expression_error(&parsed, trimmed, trimmed_span) {
            diagnostics.push(error);
            continue;
        }
        let action = match &parsed {
            RuleExpression::Transform {
                output: TransformOutput::Action(action),
                ..
            } => Some(action.clone()),
            _ => None,
        };
        rules.push(SourceAuthoredRule {
            name,
            expression: parsed,
            action,
            excluded_text: Vec::new(),
            annotations: modifiers.annotations,
            source_span: trimmed_span,
            source: Some(if source[start..trimmed_start].contains("///") {
                &source[start..trimmed_span.end]
            } else {
                trimmed
            }),
            trivia: modifiers.trivia,
            shape: modifiers.shape,
            local: modifiers.local,
            params,
            definition_kind,
        });
    }
    if let Some(span) = annotation_span {
        diagnostics.push(GrammarSourceDiagnostic::new(
            span,
            GrammarSourceDiagnosticCode::MissingAnnotatedRule,
        ));
    }
    // Unresolved targets may still be supplied by an ancestor.
    for rule in &rules {
        if rule.definition_kind != RuleDefinitionKind::Subtract {
            crate::grammar::check_references(
                &rule.expression,
                rule,
                false,
                &mut diagnostics,
                |name, parent| {
                    if parent {
                        return None;
                    }
                    rules
                        .iter()
                        .find(|r| r.name == name)
                        .map(|r| r.params.len())
                },
            );
        }
    }
    ParsedGrammarSource {
        header,
        rules,
        diagnostics,
    }
}

// A standalone fragment and a rule body share the same syntax checks.
fn expression_error<'g>(
    expression: &RuleExpression<'g>,
    source: &'g str,
    span: Span,
) -> Option<GrammarSourceDiagnostic<'g>> {
    use GrammarSourceDiagnosticCode as Code;
    let diagnostic = |code, fragment: Option<&str>| {
        let range = fragment
            .and_then(|text| fragment_span(source, span.start, text))
            .unwrap_or(span);
        GrammarSourceDiagnostic::new(range, code)
    };
    let mut error = None;
    let branches = expression.alternatives();
    for (i, branch) in branches.iter().enumerate() {
        if let Some(name) = branch.alternative_name()
            && branches[..i]
                .iter()
                .any(|prior| prior.alternative_name() == Some(name))
        {
            return Some(diagnostic(Code::DuplicateAlternative, Some(name)));
        }
    }
    expression.visit(&mut |expr| match expr {
        RuleExpression::Alternative { name, .. }
            if !valid_name(name) || !branches.iter().any(|branch| core::ptr::eq(branch, expr)) =>
        {
            error.get_or_insert((Code::InvalidAlternative, Some(*name)));
        }
        RuleExpression::Rule(name) if !valid_name(name) => {
            error.get_or_insert((Code::InvalidExpression, Some(*name)));
        }
        RuleExpression::CharacterClass(body) if !crate::class::valid_class(body) => {
            error.get_or_insert((Code::InvalidExpression, Some(*body)));
        }
        RuleExpression::Sequence(items) if items.is_empty() => {
            error.get_or_insert((Code::InvalidExpression, None));
        }
        RuleExpression::Transform {
            output: TransformOutput::Symbol(symbol),
            ..
        } if symbol.is_empty() || symbol.contains(['(', ')']) => {
            error.get_or_insert((Code::InvalidAction, Some(*symbol)));
        }
        _ => {}
    });
    error.map(|(code, fragment)| diagnostic(code, fragment))
}

fn split_rule_definition(input: &str) -> Option<(&str, RuleDefinitionKind, &str)> {
    // Prefer a spaced operator so annotation values such as @kind=atom
    // stay in the header. Keep the first compact form for plain headers.
    let mut compact = None;
    let mut in_literal = false;
    for (index, ch) in input.char_indices() {
        if ch == '`' {
            in_literal = !in_literal;
        }
        if in_literal || ch != '=' {
            continue;
        }
        let before = &input[..index];
        let (header, kind) = match before.chars().next_back() {
            Some(':') => (&before[..index - 1], RuleDefinitionKind::Override),
            Some('+') => (&before[..index - 1], RuleDefinitionKind::Extend),
            Some('-') => (&before[..index - 1], RuleDefinitionKind::Subtract),
            _ => (before, RuleDefinitionKind::Define),
        };
        let body = &input[index + 1..];
        let parts = (header, kind, body);
        if header.ends_with(char::is_whitespace) && body.starts_with(char::is_whitespace) {
            return Some(parts);
        }
        if !header.contains('@') {
            compact.get_or_insert(parts);
        }
    }
    compact
}

#[derive(Default)]
struct RuleModifiers<'g> {
    trivia: TriviaMode,
    local: bool,
    shape: RuleShape,
    annotations: Vec<RuleAnnotation<'g>>,
}

fn parse_rule_modifiers<'g>(
    input: &'g str,
    annotations: Vec<RuleAnnotation<'g>>,
) -> Option<RuleModifiers<'g>> {
    let mut result = RuleModifiers {
        annotations,
        ..RuleModifiers::default()
    };
    for modifier in split_whitespace_top_level(input) {
        match modifier {
            "raw" if result.trivia == TriviaMode::Default => result.trivia = TriviaMode::Raw,
            "lexical" if result.trivia == TriviaMode::Default => {
                result.trivia = TriviaMode::Lexical
            }
            "local" if !result.local => result.local = true,
            "inline" | "collapse" | "token" => {
                if result.shape != RuleShape::Node {
                    return None;
                }
                result.shape = match modifier {
                    "inline" => RuleShape::Inline,
                    "collapse" => RuleShape::Collapse,
                    _ => RuleShape::Token,
                };
            }
            _ => result.annotations.push(parse_rule_annotation(modifier)?),
        }
    }
    Some(result)
}

fn parse_rule_annotation(input: &str) -> Option<RuleAnnotation<'_>> {
    let body = input.strip_prefix('@')?;
    let (name, value) = match body.split_once('=') {
        Some((name, value)) => (name.trim(), Some(value.trim())),
        None => (body.trim(), None),
    };
    if !valid_name(name) || value.is_some_and(str::is_empty) {
        return None;
    }
    Some(RuleAnnotation::new(name, value))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_named_binding_char)
}

// The grammar reader builds recursive values. Bound its descent independently
// of input parsing, which uses the matcher's explicit stacks.
const MAX_NESTING: usize = 64;

/// Parse and check the right-hand side of a rule before inserting it into
/// a grammar. Diagnostic byte spans are relative to `expression`.
/// References and argument counts are checked when the grammar is assembled.
///
/// ```rust
/// use arbeto::{try_parse_rule_expression, GrammarSourceDiagnosticCode, SourceAuthoredRule};
/// let body = try_parse_rule_expression("[0-9]+")?;
/// let rule = SourceAuthoredRule::new("number", body);
/// let error = try_parse_rule_expression("[0-9] |").unwrap_err();
/// assert_eq!(error.code(), GrammarSourceDiagnosticCode::InvalidExpression);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn try_parse_rule_expression(
    expression: &str,
) -> Result<RuleExpression<'_>, GrammarSourceDiagnostic<'_>> {
    let span = Span::new(0, expression.len());
    if expression.trim().is_empty() {
        return Err(GrammarSourceDiagnostic::new(
            span,
            GrammarSourceDiagnosticCode::EmptyBody,
        ));
    }
    let parsed = parse_rule_expression(expression);
    if let Some(error) = expression_error(&parsed, expression, span) {
        return Err(error);
    }
    Ok(parsed)
}

/// Parse a rule expression permissively, retaining incomplete structure.
///
/// Use [`try_parse_rule_expression`] for user input or [`crate::Grammar::compile`]
/// for a complete grammar. Missing operands and nesting beyond 64 levels
/// become empty sequences here. Assembling these directly into a grammar
/// can let malformed expressions match empty input.
#[must_use]
pub fn parse_rule_expression(expression: &str) -> RuleExpression<'_> {
    expression_at(expression, 0)
}

fn expression_at(expression: &str, depth: usize) -> RuleExpression<'_> {
    if depth > MAX_NESTING {
        return RuleExpression::Sequence(Vec::new());
    }
    let trimmed = expression.trim();
    if let Some((input, output)) = split_transform_top_level(trimmed) {
        let parsed_input = expression_at(input, depth + 1);
        // Collect `name:expr` binding names from the matched portion so the
        // action parser can resolve bare identifiers to CaptureByName when a
        // binding exists.
        let mut bindings = Vec::new();
        collect_binding_names(&parsed_input, &mut bindings);
        return RuleExpression::transform(
            parsed_input,
            parse_transform_output(output.trim(), &bindings),
        );
    }
    let choices = split_top_level(trimmed, '|');
    if choices.len() > 1 {
        return RuleExpression::choice(
            choices
                .into_iter()
                .map(|part| expression_at(part, depth + 1))
                .collect::<Vec<_>>(),
        );
    }
    let mut terms = split_whitespace_top_level(trimmed);
    let label = terms.last().and_then(|term| term.strip_prefix('#'));
    if label.is_some() {
        terms.pop();
    }
    let body = RuleExpression::sequence(
        terms
            .into_iter()
            .map(|term| parse_rule_term(term, depth))
            .collect::<Vec<_>>(),
    );
    match label {
        Some(name) => RuleExpression::alternative(name, body),
        None => body,
    }
}

fn split_transform_top_level(input: &str) -> Option<(&str, &str)> {
    let (index, _) = top_level_chars(input)
        .find(|(index, ch)| *ch == '=' && input[*index..].starts_with("=>"))?;
    Some((input[..index].trim(), input[index + 2..].trim()))
}

fn parse_transform_output<'g>(output: &'g str, bindings: &[&'g str]) -> TransformOutput<'g> {
    if let Some(action) = parse_grammar_action_with_bindings(output, bindings) {
        return TransformOutput::Action(action);
    }
    output
        .strip_prefix('`')
        .and_then(|inner| inner.strip_suffix('`'))
        .map_or_else(|| TransformOutput::Symbol(output), TransformOutput::Literal)
}

/// Parses an action descriptor.
///
/// Returns `None` when the input is not shaped like `name(arg: value, ...)`
/// or any field is malformed or nested more than 64 levels deep.
/// [`parse_grammar_source`] calls this for transform output after `=>`.
#[must_use]
pub fn parse_grammar_action(output: &str) -> Option<GrammarAction<'_>> {
    parse_grammar_action_with_bindings(output, &[])
}

/// Like [`parse_grammar_action`], with the bindings declared in the rule.
/// Both `name` and `name*` select by binding when one is in scope, and by
/// rule name otherwise.
#[must_use]
pub fn parse_grammar_action_with_bindings<'g>(
    output: &'g str,
    bindings: &[&'g str],
) -> Option<GrammarAction<'g>> {
    action_at(output, bindings, 0)
}

fn action_at<'g>(output: &'g str, bindings: &[&'g str], depth: usize) -> Option<GrammarAction<'g>> {
    let trimmed = output.trim();
    let (name, args) = trimmed.split_once('(')?;
    let args = args.strip_suffix(')')?;
    if !valid_name(name.trim()) {
        return None;
    }
    Some(GrammarAction::new(
        name.trim(),
        parse_action_fields(args, bindings, depth)?,
    ))
}

fn parse_action_fields<'g>(
    input: &'g str,
    bindings: &[&'g str],
    depth: usize,
) -> Option<Vec<GrammarActionArg<'g>>> {
    let args = split_action_args(input)?;
    let mut fields: Vec<GrammarActionArg<'g>> = Vec::with_capacity(args.len());
    for arg in args {
        let (name, value) = arg.split_once(':')?;
        let name = name.trim();
        if !valid_name(name) || fields.iter().any(|field| field.name == name) {
            return None;
        }
        fields.push(GrammarActionArg::new(
            name,
            parse_grammar_action_term(value.trim(), bindings, depth + 1)?,
        ));
    }
    Some(fields)
}

fn parse_grammar_action_term<'g>(
    trimmed: &'g str,
    bindings: &[&'g str],
    depth: usize,
) -> Option<GrammarActionTerm<'g>> {
    use GrammarActionTerm as Term;
    if depth > MAX_NESTING {
        return None;
    }
    if trimmed == "true" || trimmed == "false" {
        return Some(Term::Bool(trimmed == "true"));
    }
    for quote in ['"', '`'] {
        if let Some(inner) = trimmed.strip_prefix(quote) {
            return Some(Term::Literal(inner.strip_suffix(quote)?));
        }
    }
    if let Ok(integer) = trimmed.parse::<i64>() {
        return Some(Term::Integer(integer));
    }
    if let Some(inner) = trimmed.strip_prefix('[') {
        let items = split_action_args(inner.strip_suffix(']')?)?
            .into_iter()
            .map(|item| parse_grammar_action_term(item, bindings, depth + 1))
            .collect::<Option<_>>()?;
        return Some(Term::List(items));
    }
    if let Some(inner) = trimmed.strip_prefix('{') {
        return Some(Term::Record(parse_action_fields(
            inner.strip_suffix('}')?,
            bindings,
            depth,
        )?));
    }
    if trimmed.contains('(') {
        return Some(Term::Call(Box::new(action_at(trimmed, bindings, depth)?)));
    }
    let star = trimmed.strip_suffix('*');
    let name = star.unwrap_or(trimmed).trim();
    valid_name(name).then_some(match (bindings.contains(&name), star.is_some()) {
        (true, true) => Term::CaptureAllByName { name },
        (true, false) => Term::CaptureByName { name },
        (false, true) => Term::CaptureAll { rule: name },
        (false, false) => Term::Capture { rule: name },
    })
}

fn split_action_args(input: &str) -> Option<Vec<&str>> {
    if input.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_string = false;
    let mut in_literal = false;
    let mut paren_depth = 0_i32;
    let mut bracket_depth = 0_i32;
    let mut brace_depth = 0_i32;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' if !in_literal => in_string = !in_string,
            '`' if !in_string => in_literal = !in_literal,
            '(' if !in_string && !in_literal => paren_depth += 1,
            ')' if !in_string && !in_literal => paren_depth -= 1,
            '[' if !in_string && !in_literal => bracket_depth += 1,
            ']' if !in_string && !in_literal => bracket_depth -= 1,
            '{' if !in_string && !in_literal => brace_depth += 1,
            '}' if !in_string && !in_literal => brace_depth -= 1,
            ',' if !in_string
                && !in_literal
                && paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0 =>
            {
                parts.push(input[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(input[start..].trim());
    if in_string
        || in_literal
        || paren_depth != 0
        || bracket_depth != 0
        || brace_depth != 0
        || parts.iter().any(|part| part.is_empty())
    {
        return None;
    }
    Some(parts)
}

/// Recognizes a `name:rest` binding prefix on a rule term.
///
/// Returns `Some((name, rest))` when `input` begins with an identifier
/// shaped like a rule name immediately followed by a colon that is
/// neither doubled (`::` is a literal token elsewhere) nor inside a
/// backtick literal. The function tolerates trailing characters in
/// `rest` and lets the caller decide how to parse them.
fn parse_named_prefix(input: &str) -> Option<(&str, &str)> {
    let mut chars = input.char_indices();
    let mut name_end = None;
    for (index, ch) in chars.by_ref() {
        if is_named_binding_char(ch) {
            name_end = Some(index + ch.len_utf8());
            continue;
        }
        if ch == ':' {
            let name_end = name_end?;
            // Reject `::` — that's a literal token (e.g. base_loko's `::`).
            let after_colon = index + ch.len_utf8();
            if input[after_colon..].starts_with(':') {
                return None;
            }
            let name = &input[..name_end];
            let rest = input[after_colon..].trim_start();
            if rest.is_empty() {
                return None;
            }
            return Some((name, rest));
        }
        return None;
    }
    None
}

fn is_named_binding_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '?' | '$')
}

/// Collects every `name:expr` binding name in this rule expression.
///
/// Used by the action parser so that bare identifiers in action
/// arguments resolve to [`GrammarActionTerm::CaptureByName`] when a
/// binding of that name exists on the matched rule, falling back to
/// [`GrammarActionTerm::Capture`] when no binding is in scope.
fn collect_binding_names<'g>(expression: &RuleExpression<'g>, out: &mut Vec<&'g str>) {
    expression.visit(&mut |expr| {
        if let RuleExpression::Named { name, .. } = expr
            && !out.contains(name)
        {
            out.push(name);
        }
    });
}

fn parse_rule_term(term: &str, depth: usize) -> RuleExpression<'_> {
    if depth > MAX_NESTING {
        return RuleExpression::Sequence(Vec::new());
    }
    let trimmed = term.trim();
    if let Some(inner) = trimmed.strip_prefix('&') {
        return RuleExpression::and(parse_rule_term(inner, depth + 1));
    }
    if let Some(inner) = trimmed.strip_prefix('!') {
        return RuleExpression::not(parse_rule_term(inner, depth + 1));
    }
    if let Some(inner) = trimmed.strip_prefix('^') {
        return RuleExpression::cut(parse_rule_term(inner, depth + 1));
    }
    if let Some((name, rest)) = parse_named_prefix(trimmed) {
        return RuleExpression::named(name, parse_rule_term(rest, depth + 1));
    }
    if let Some(inner) = trimmed.strip_suffix('*') {
        return RuleExpression::zero_or_more(expression_at(inner, depth + 1));
    }
    if let Some(inner) = trimmed.strip_suffix('+') {
        return RuleExpression::one_or_more(expression_at(inner, depth + 1));
    }
    if let Some(inner) = trimmed.strip_suffix('?') {
        return RuleExpression::optional(expression_at(inner, depth + 1));
    }
    if let Some(inner) = trimmed
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
    {
        return expression_at(inner, depth + 1);
    }
    if let Some(args) = trimmed
        .strip_prefix("nest(")
        .and_then(|s| s.strip_suffix(')'))
    {
        fn literal(arg: &str) -> Option<&str> {
            arg.strip_prefix('`')?
                .strip_suffix('`')
                .filter(|s| !s.contains('`'))
        }
        if let [open, body, close] = split_top_level(args, ',').as_slice()
            && let (Some(open), Some(close)) = (literal(open), literal(close))
            && let Some(group) = RuleExpression::nest(open, expression_at(body, depth + 1), close)
        {
            return group;
        }
        return RuleExpression::rule(trimmed);
    }
    if let Some(inner) = trimmed
        .strip_prefix("until(")
        .and_then(|inner| inner.strip_suffix(')'))
        .and_then(|inner| {
            inner
                .trim()
                .strip_prefix('`')
                .and_then(|inner| inner.strip_suffix('`'))
        })
    {
        return RuleExpression::until_literal(inner);
    }
    // Lower a keyword to ordinary syntax so overrides, lookahead reads
    // and code generation all see the same grammar-defined boundary.
    if let Some(inner) = trimmed.strip_prefix("k`").and_then(|s| s.strip_suffix('`')) {
        return RuleExpression::keyword(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix("i`")
        .and_then(|inner| inner.strip_suffix('`'))
    {
        return RuleExpression::ascii_caseless_literal(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix('`')
        .and_then(|inner| inner.strip_suffix('`'))
    {
        return RuleExpression::literal(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
    {
        return RuleExpression::character_class(inner);
    }
    if let Some((rule, args)) = parse_apply_term(trimmed, depth) {
        return RuleExpression::apply(rule, args);
    }
    if let Some(name) = trimmed.strip_prefix("super.") {
        let name = name.trim();
        if !name.is_empty() && name.chars().all(is_named_binding_char) {
            return RuleExpression::Super(name);
        }
    }
    RuleExpression::rule(trimmed)
}

/// Extracts the base name, any parametric definition parameters, and the
/// trailing modifier token from a rule-definition header.
///
/// Returns `(base, params, remainder)` where `remainder` is the trimmed
/// text after `base<params>`. For non-parametric rules `params` is empty.
fn extract_rule_name_header(name: &str) -> Option<(&str, Vec<&str>, &str)> {
    let trimmed = name.trim();
    let mut base_end = trimmed.len();
    for (idx, ch) in trimmed.char_indices() {
        if !is_named_binding_char(ch) {
            base_end = idx;
            break;
        }
    }
    let base = &trimmed[..base_end];
    if base.is_empty() {
        return None;
    }
    let rest = trimmed[base_end..].trim_start();
    if let Some(inside) = rest.strip_prefix('<') {
        // Find the matching `>` at angle-depth zero (outside backticks).
        let mut depth = 1_i32;
        let mut in_literal = false;
        let mut end_index = None;
        for (idx, ch) in inside.char_indices() {
            match ch {
                '`' => in_literal = !in_literal,
                '<' if !in_literal => depth += 1,
                '>' if !in_literal => {
                    depth -= 1;
                    if depth == 0 {
                        end_index = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end_index = end_index?;
        let params_body = &inside[..end_index];
        let after = inside[end_index + 1..].trim_start();
        let params: Vec<&str> = params_body.split(',').map(str::trim).collect();
        Some((base, params, after))
    } else {
        Some((base, Vec::new(), rest))
    }
}

/// Recognizes a parametric rule invocation of the shape
/// `rule-name<arg, arg, ...>`.
///
/// The angle bracket must be glued to the rule name (no whitespace) and
/// the closing `>` must be the final byte of the trimmed term. Returns
/// `None` when the shape doesn't match so the caller can fall back to a
/// plain rule reference.
fn parse_apply_term(input: &str, depth: usize) -> Option<(&str, Vec<RuleExpression<'_>>)> {
    let trimmed = input.trim();
    if !trimmed.ends_with('>') {
        return None;
    }
    let mut name_end = None;
    for (idx, ch) in trimmed.char_indices() {
        if is_named_binding_char(ch) {
            continue;
        }
        if ch == '<' && idx > 0 {
            name_end = Some(idx);
        }
        break;
    }
    let name_end = name_end?;
    let name = &trimmed[..name_end];
    // Strip the closing `>` (the final byte) and the opening `<`.
    let body = &trimmed[name_end + 1..trimmed.len() - 1];
    if body.trim().is_empty() {
        return Some((name, Vec::new()));
    }
    let args = split_top_level(body, ',')
        .into_iter()
        .map(|part| expression_at(part, depth + 1))
        .collect();
    Some((name, args))
}

/// Only punctuation outside tokens and nested expressions can separate
/// alternatives, arguments, terms or a transform. In particular, an escaped
/// closing bracket is data inside a character class.
fn top_level_chars(input: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut literal = false;
    let mut class = false;
    let mut escaped = false;
    let mut comment = false;
    let mut groups = 0_usize;
    let mut angles = 0_usize;
    input.char_indices().filter(move |&(index, ch)| {
        if class {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == ']' {
                class = false;
            }
            return false;
        }
        if literal {
            literal = ch != '`';
            return false;
        }
        if !comment && ch == '/' && input[index..].starts_with("//") {
            comment = true;
        }
        if comment {
            comment = ch != '\n';
            if comment {
                return false;
            }
        }
        match ch {
            '`' => literal = true,
            '[' => class = true,
            '(' => groups += 1,
            ')' => groups = groups.saturating_sub(1),
            '<' => angles += 1,
            '>' if !input[..index].ends_with('=') => angles = angles.saturating_sub(1),
            _ => return groups == 0 && angles == 0,
        }
        false
    })
}

fn split_top_level(input: &str, delimiter: char) -> Vec<&str> {
    split_on(input, |ch| ch == delimiter, true)
}

fn split_whitespace_top_level(input: &str) -> Vec<&str> {
    let mut terms = split_on(input, char::is_whitespace, false);
    terms.retain(|term| !term.starts_with("//"));
    terms
}

fn split_on(input: &str, separator: impl Fn(char) -> bool, keep_empty: bool) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, ch) in top_level_chars(input) {
        if separator(ch) {
            let part = input[start..index].trim();
            if keep_empty || !part.is_empty() {
                parts.push(part);
            }
            start = index + ch.len_utf8();
        }
    }
    let last = input[start..].trim();
    if keep_empty || !last.is_empty() {
        parts.push(last);
    }
    parts
}

#[cfg(test)]
mod fragment_tests {
    use super::*;
    use GrammarSourceDiagnosticCode as Code;

    #[test]
    fn nested_groups_preserve_the_syntax_and_bindings_of_an_ordinary_sequence() {
        let source = "nest(`«`, item:word (`,` word)*, `»`)";
        let expr = try_parse_rule_expression(source).unwrap();
        assert_eq!(alloc::format!("{expr}"), source);
        let marked = crate::Grammar::compile(
            "rule list = nest(`«`, item:word (`,` word)*, `»`)
             rule word = [a-z]+",
        )
        .unwrap();
        let plain = crate::Grammar::compile(
            "rule list = `«` item:word (`,` word)* `»`
             rule word = [a-z]+",
        )
        .unwrap();
        let facts = marked.consumption();
        let list = marked.effective_rule("list").unwrap();
        assert_eq!(facts.minimum_bytes(list.declaration_id), Some(5));
        for text in [" «a, b»", "«a,", "«»"] {
            let actual = marked.parser().inspect("list", text, 10);
            let expected = plain.parser().inspect("list", text, 10);
            assert_eq!(actual.root(), expected.root());
            assert_eq!(actual.errors, expected.errors);
        }
        for bad in [
            "nest(``, word, `)`)",
            "nest(`(`, word, ``)",
            "nest(open, word, close)",
            "nest(`(`,, `)`)",
            "nest(`(`, word)",
        ] {
            assert!(try_parse_rule_expression(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn fragments_and_declarations_reject_the_same_syntax() {
        let deep = alloc::format!("{}x{}", "(".repeat(65), ")".repeat(65));
        for text in [
            " ",
            "[0-9] |",
            "()",
            "[a] => bad(",
            "x #one | y #one",
            &deep,
        ] {
            let error = try_parse_rule_expression(text).unwrap_err();
            let source = alloc::format!("rule test = {text}");
            let grammar = parse_grammar_source(&source);
            assert_eq!(error.code(), grammar.diagnostics[0].code(), "{text}");
        }
        let error = try_parse_rule_expression(" `π` bad!").unwrap_err();
        assert_eq!(error.code(), Code::InvalidExpression);
        assert_eq!(error.span(), Span::new(6, 10));
        assert!(try_parse_rule_expression("not-yet-defined").is_ok());
    }
}
