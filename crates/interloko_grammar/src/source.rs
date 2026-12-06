//! Line-oriented grammar source, rule expression, and action descriptor parsers.
//!
//! This module owns [`GrammarSourceHeader`], [`ParsedGrammarSource`],
//! [`parse_grammar_source`], [`parse_grammar_source_full`],
//! [`parse_grammar_source_with_diagnostics`], [`parse_rule_expression`],
//! [`parse_grammar_action`], and [`parse_grammar_action_with_bindings`].

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::Span;
use crate::error::{GrammarSourceDiagnostic, GrammarSourceDiagnosticCode};
use crate::expr::{
    GrammarAction, GrammarActionArg, GrammarActionTerm, RuleExpression, TransformOutput,
    walk_apply_nodes,
};
use crate::grammar::{RuleAnnotation, RuleDefinitionKind, SourceAuthoredRule, TriviaMode};

/// Parses the small line-oriented grammar source format.
///
/// Returns one [`SourceAuthoredRule`] per `rule ... = ...` line. Pass the
/// returned slice to [`interpret_region`](crate::interpret_region) to match source text, or inspect the
/// rules to build documentation, projections, or caller-owned action tables.
///
/// This entry point silently discards malformed lines. Use
/// [`parse_grammar_source_with_diagnostics`] when grammar-source diagnostics
/// are needed; [`parse_grammar_source_full`] also surfaces the
/// `grammar X extends Y` header for inheritance-aware callers.
#[must_use]
pub fn parse_grammar_source(source: &str) -> Vec<SourceAuthoredRule<'_>> {
    parse_grammar_source_with_diagnostics(source).0
}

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

/// Bundle returned by [`parse_grammar_source_full`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedGrammarSource<'g> {
    /// Captured `grammar` header.
    pub header: GrammarSourceHeader<'g>,
    /// Rules parsed from `rule ... = ...` lines.
    pub rules: Vec<SourceAuthoredRule<'g>>,
    /// Structural diagnostics from grammar-source parsing.
    pub diagnostics: Vec<GrammarSourceDiagnostic>,
}

/// Parses grammar source and returns rules, diagnostics, and the
/// optional `grammar X extends Y` header.
///
/// Equivalent to [`parse_grammar_source_with_diagnostics`] but also
/// surfaces the header so inheritance-aware callers can resolve
/// parent grammars.
#[must_use]
pub fn parse_grammar_source_full(source: &str) -> ParsedGrammarSource<'_> {
    let (rules, diagnostics, header) = parse_grammar_source_inner(source);
    ParsedGrammarSource {
        header,
        rules,
        diagnostics,
    }
}

/// Parses grammar source and returns rules alongside structural diagnostics.
///
/// Diagnostics are stable, code-tagged structural reports for malformed lines:
/// missing `rule` keyword, missing `=`, empty name, empty body, or duplicate
/// rule names. The first occurrence of a duplicate name wins (matching the
/// existing first-wins lookup semantics); subsequent duplicates are reported
/// and skipped. Empty lines, comments, the `grammar` header, and the trailing
/// `end` are not reported.
#[must_use]
pub fn parse_grammar_source_with_diagnostics(
    source: &str,
) -> (Vec<SourceAuthoredRule<'_>>, Vec<GrammarSourceDiagnostic>) {
    let (rules, diagnostics, _header) = parse_grammar_source_inner(source);
    (rules, diagnostics)
}

fn parse_grammar_source_inner(
    source: &str,
) -> (
    Vec<SourceAuthoredRule<'_>>,
    Vec<GrammarSourceDiagnostic>,
    GrammarSourceHeader<'_>,
) {
    let mut rules = Vec::<SourceAuthoredRule<'_>>::new();
    let mut diagnostics = Vec::new();
    let mut header = GrammarSourceHeader::default();
    let mut offset = 0_usize;
    for line in source.split_inclusive('\n') {
        let line_start = offset;
        let line_end = offset + line.len();
        offset = line_end;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed == "end" {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("grammar ") {
            // Header lines: `grammar X` or `grammar X extends Y`.
            // First header wins; subsequent ones are ignored silently
            // (consistent with how malformed lines beyond the first are
            // currently handled).
            if header.name.is_none() {
                let (name, extends) = if let Some((name, parent)) = rest.split_once(" extends ") {
                    (name.trim(), Some(parent.trim()))
                } else {
                    (rest.trim(), None)
                };
                if !name.is_empty() {
                    header.name = Some(name);
                }
                if let Some(parent) = extends
                    && !parent.is_empty()
                {
                    header.extends = Some(parent);
                }
            }
            continue;
        }
        let leading = line.find(trimmed).unwrap_or(0);
        let trimmed_start = line_start + leading;
        let trimmed_span = Span::new(trimmed_start, trimmed_start + trimmed.len());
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
        let Some((trivia, annotations)) = parse_rule_modifiers(modifier_remainder) else {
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
        let parsed = parse_rule_expression(expression);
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
            annotations,
            source_span: trimmed_span,
            trivia,
            params,
            definition_kind,
        });
    }
    validate_parametric_arity(&rules, &mut diagnostics);
    (rules, diagnostics, header)
}

fn split_rule_definition(input: &str) -> Option<(&str, RuleDefinitionKind, &str)> {
    if let Some((index, kind, op_len)) = find_spaced_rule_separator(input) {
        return Some((&input[..index], kind, &input[index + op_len..]));
    }
    let (index, kind, op_len) = find_first_rule_separator(input)?;
    let header = &input[..index];
    (!header.contains('@')).then_some((header, kind, &input[index + op_len..]))
}

fn find_spaced_rule_separator(input: &str) -> Option<(usize, RuleDefinitionKind, usize)> {
    let mut in_literal = false;
    for (index, ch) in input.char_indices() {
        match ch {
            '`' => in_literal = !in_literal,
            ':' | '+' if !in_literal => {
                let kind = if ch == ':' {
                    RuleDefinitionKind::Override
                } else {
                    RuleDefinitionKind::Extend
                };
                let rest = &input[index + ch.len_utf8()..];
                if rest.starts_with('=')
                    && input[..index]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace)
                    && rest['='.len_utf8()..]
                        .chars()
                        .next()
                        .is_some_and(char::is_whitespace)
                {
                    return Some((index, kind, ch.len_utf8() + '='.len_utf8()));
                }
            }
            '=' if !in_literal
                && input[..index]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
                && input[index + ch.len_utf8()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace) =>
            {
                return Some((index, RuleDefinitionKind::Define, '='.len_utf8()));
            }
            _ => {}
        }
    }
    None
}

fn find_first_rule_separator(input: &str) -> Option<(usize, RuleDefinitionKind, usize)> {
    let mut in_literal = false;
    for (index, ch) in input.char_indices() {
        match ch {
            '`' => in_literal = !in_literal,
            ':' if !in_literal && input[index + ch.len_utf8()..].starts_with('=') => {
                return Some((
                    index,
                    RuleDefinitionKind::Override,
                    ch.len_utf8() + '='.len_utf8(),
                ));
            }
            '+' if !in_literal && input[index + ch.len_utf8()..].starts_with('=') => {
                return Some((
                    index,
                    RuleDefinitionKind::Extend,
                    ch.len_utf8() + '='.len_utf8(),
                ));
            }
            '=' if !in_literal => {
                return Some((index, RuleDefinitionKind::Define, '='.len_utf8()));
            }
            _ => {}
        }
    }
    None
}

/// Walks each rule's body for [`RuleExpression::Apply`] invocations and
/// reports arity mismatches against locally-declared parametric rules.
///
/// Apply nodes that reference a rule not present in `rules` are skipped
/// — they may be supplied by a parent grammar via inheritance, and
/// cross-grammar arity checks need access to the merged rule set.
fn validate_parametric_arity<'g>(
    rules: &[SourceAuthoredRule<'g>],
    diagnostics: &mut Vec<GrammarSourceDiagnostic>,
) {
    for rule in rules {
        walk_apply_nodes(&rule.expression, &mut |target, args| {
            if let Some(declared) = rules.iter().find(|candidate| candidate.name == target)
                && declared.params.len() != args.len()
            {
                diagnostics.push(GrammarSourceDiagnostic::new(
                    rule.source_span,
                    GrammarSourceDiagnosticCode::ParametricRuleArityMismatch,
                ));
            }
        });
    }
}

fn parse_rule_modifiers(input: &str) -> Option<(TriviaMode, Vec<RuleAnnotation<'_>>)> {
    let mut trivia = TriviaMode::Default;
    let mut annotations = Vec::new();
    for modifier in split_whitespace_top_level(input) {
        if modifier == "raw" {
            trivia = TriviaMode::Raw;
        } else {
            let annotation = parse_rule_annotation(modifier)?;
            annotations.push(annotation);
        }
    }
    Some((trivia, annotations))
}

fn parse_rule_annotation(input: &str) -> Option<RuleAnnotation<'_>> {
    let body = input.strip_prefix('@')?;
    let (name, value) = match body.split_once('=') {
        Some((name, value)) => (name.trim(), Some(value.trim())),
        None => (body.trim(), None),
    };
    if !valid_annotation_name(name) || value.is_some_and(str::is_empty) {
        return None;
    }
    Some(RuleAnnotation::new(name, value))
}

fn valid_annotation_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_named_binding_char)
}

/// Parses one grammar rule expression.
///
/// This is useful for tests, tools, or host-projected grammars that already
/// have the rule name and only need the right-hand side. Use
/// [`parse_grammar_source`] when parsing complete grammar files.
#[must_use]
pub fn parse_rule_expression(expression: &str) -> RuleExpression<'_> {
    let trimmed = expression.trim();
    if let Some((input, output)) = split_transform_top_level(trimmed) {
        let parsed_input = parse_rule_expression(input);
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
                .map(parse_rule_expression)
                .collect::<Vec<_>>(),
        );
    }
    let terms = split_whitespace_top_level(trimmed);
    RuleExpression::sequence(terms.into_iter().map(parse_rule_term).collect::<Vec<_>>())
}

fn split_transform_top_level(input: &str) -> Option<(&str, &str)> {
    let mut depth = 0_i32;
    let mut angle_depth = 0_i32;
    let mut in_literal = false;
    let mut chars = input.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '`' => in_literal = !in_literal,
            '(' if !in_literal => depth += 1,
            ')' if !in_literal => depth -= 1,
            '<' if !in_literal => angle_depth += 1,
            '>' if !in_literal && angle_depth > 0 => angle_depth -= 1,
            '=' if !in_literal
                && depth == 0
                && angle_depth == 0
                && matches!(chars.peek(), Some((_, '>'))) =>
            {
                let output_start = index + "=>".len();
                return Some((input[..index].trim(), input[output_start..].trim()));
            }
            _ => {}
        }
    }
    None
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
/// Returns `None` when the input is not shaped like `name(arg: value, ...)`.
/// [`parse_grammar_source`] calls this for transform output after `=>`.
#[must_use]
pub fn parse_grammar_action(output: &str) -> Option<GrammarAction<'_>> {
    parse_grammar_action_with_bindings(output, &[])
}

/// Same as [`parse_grammar_action`] but resolves bare identifiers to
/// [`GrammarActionTerm::CaptureByName`] when they match one of the
/// provided binding names (typically the binding set of the rule the
/// action is attached to).
#[must_use]
pub fn parse_grammar_action_with_bindings<'g>(
    output: &'g str,
    bindings: &[&'g str],
) -> Option<GrammarAction<'g>> {
    let trimmed = output.trim();
    let (name, args) = trimmed.split_once('(')?;
    let args = args.strip_suffix(')')?;
    Some(GrammarAction::new(
        name.trim(),
        split_action_args(args)
            .into_iter()
            .filter_map(|arg| parse_grammar_action_arg(arg, bindings))
            .collect(),
    ))
}

fn parse_grammar_action_arg<'g>(
    arg: &'g str,
    bindings: &[&'g str],
) -> Option<GrammarActionArg<'g>> {
    let (name, value) = arg.split_once(':')?;
    Some(GrammarActionArg::new(
        name.trim(),
        parse_grammar_action_term(value.trim(), bindings),
    ))
}

fn parse_grammar_action_term<'g>(value: &'g str, bindings: &[&'g str]) -> GrammarActionTerm<'g> {
    let trimmed = value.trim();
    if trimmed == "true" {
        return GrammarActionTerm::Bool(true);
    }
    if trimmed == "false" {
        return GrammarActionTerm::Bool(false);
    }
    if let Some(inner) = trimmed
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('`')
                .and_then(|inner| inner.strip_suffix('`'))
        })
    {
        return GrammarActionTerm::Literal(inner);
    }
    if let Ok(integer) = trimmed.parse::<i64>() {
        return GrammarActionTerm::Integer(integer);
    }
    if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
    {
        return GrammarActionTerm::List(
            split_action_args(inner)
                .into_iter()
                .map(|item| parse_grammar_action_term(item, bindings))
                .collect(),
        );
    }
    if let Some(inner) = trimmed
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
    {
        return GrammarActionTerm::Record(
            split_action_args(inner)
                .into_iter()
                .filter_map(|arg| parse_grammar_action_arg(arg, bindings))
                .collect(),
        );
    }
    if trimmed.ends_with(')')
        && trimmed.contains('(')
        && let Some(action) = parse_grammar_action_with_bindings(trimmed, bindings)
    {
        return GrammarActionTerm::Call(Box::new(action));
    }
    if let Some(rule) = trimmed.strip_suffix('*') {
        return GrammarActionTerm::CaptureAll { rule: rule.trim() };
    }
    if bindings.contains(&trimmed) {
        return GrammarActionTerm::CaptureByName { name: trimmed };
    }
    GrammarActionTerm::Capture { rule: trimmed }
}

fn split_action_args(input: &str) -> Vec<&str> {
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
    parts.into_iter().filter(|part| !part.is_empty()).collect()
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
    match expression {
        RuleExpression::Named { name, inner } => {
            if !out.contains(name) {
                out.push(name);
            }
            collect_binding_names(inner, out);
        }
        RuleExpression::Sequence(items) | RuleExpression::Choice(items) => {
            for item in items {
                collect_binding_names(item, out);
            }
        }
        RuleExpression::Optional(item)
        | RuleExpression::OneOrMore(item)
        | RuleExpression::ZeroOrMore(item)
        | RuleExpression::And(item)
        | RuleExpression::Not(item)
        | RuleExpression::Cut(item) => collect_binding_names(item, out),
        RuleExpression::Transform { input, .. } => collect_binding_names(input, out),
        RuleExpression::Apply { args, .. } => {
            for arg in args {
                collect_binding_names(arg, out);
            }
        }
        RuleExpression::Rule(_)
        | RuleExpression::Super(_)
        | RuleExpression::Literal(_)
        | RuleExpression::CharacterClass(_)
        | RuleExpression::UntilLiteral(_) => {}
    }
}

fn parse_rule_term(term: &str) -> RuleExpression<'_> {
    let trimmed = term.trim();
    if let Some(inner) = trimmed.strip_prefix('&') {
        return RuleExpression::and(parse_rule_term(inner));
    }
    if let Some(inner) = trimmed.strip_prefix('!') {
        return RuleExpression::not(parse_rule_term(inner));
    }
    if let Some(inner) = trimmed.strip_prefix('^') {
        return RuleExpression::cut(parse_rule_term(inner));
    }
    if let Some((name, rest)) = parse_named_prefix(trimmed) {
        return RuleExpression::named(name, parse_rule_term(rest));
    }
    if let Some(inner) = trimmed.strip_suffix('*') {
        return RuleExpression::zero_or_more(parse_rule_expression(inner));
    }
    if let Some(inner) = trimmed.strip_suffix('+') {
        return RuleExpression::one_or_more(parse_rule_expression(inner));
    }
    if let Some(inner) = trimmed.strip_suffix('?') {
        return RuleExpression::optional(parse_rule_expression(inner));
    }
    if let Some(inner) = trimmed
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
    {
        return parse_rule_expression(inner);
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
    if let Some((rule, args)) = parse_apply_term(trimmed) {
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
        let params: Vec<&str> = params_body
            .split(',')
            .map(str::trim)
            .filter(|param| !param.is_empty())
            .collect();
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
fn parse_apply_term(input: &str) -> Option<(&str, Vec<RuleExpression<'_>>)> {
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
    let args = split_top_level(body, ',')
        .into_iter()
        .map(parse_rule_expression)
        .collect();
    Some((name, args))
}

fn split_top_level(input: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0_i32;
    let mut angle_depth = 0_i32;
    let mut in_literal = false;
    for (index, ch) in input.char_indices() {
        match ch {
            '`' => in_literal = !in_literal,
            '(' if !in_literal => depth += 1,
            ')' if !in_literal => depth -= 1,
            '<' if !in_literal => angle_depth += 1,
            '>' if !in_literal && angle_depth > 0 => angle_depth -= 1,
            _ if ch == delimiter && !in_literal && depth == 0 && angle_depth == 0 => {
                parts.push(input[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(input[start..].trim());
    parts.into_iter().filter(|part| !part.is_empty()).collect()
}

fn split_whitespace_top_level(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = None;
    let mut depth = 0_i32;
    let mut angle_depth = 0_i32;
    let mut in_literal = false;
    let mut in_class = false;
    for (index, ch) in input.char_indices() {
        if start.is_none()
            && (!ch.is_whitespace() || in_literal || in_class || depth > 0 || angle_depth > 0)
        {
            start = Some(index);
        }
        match ch {
            '`' if !in_class => in_literal = !in_literal,
            '[' if !in_literal => in_class = true,
            ']' if !in_literal => in_class = false,
            '(' if !in_literal && !in_class => depth += 1,
            ')' if !in_literal && !in_class => depth -= 1,
            '<' if !in_literal && !in_class => angle_depth += 1,
            '>' if !in_literal && !in_class && angle_depth > 0 => angle_depth -= 1,
            _ if ch.is_whitespace()
                && !in_literal
                && !in_class
                && depth == 0
                && angle_depth == 0 =>
            {
                if let Some(start_index) = start.take() {
                    parts.push(input[start_index..index].trim());
                }
            }
            _ => {}
        }
    }
    if let Some(start_index) = start {
        parts.push(input[start_index..].trim());
    }
    parts.into_iter().filter(|part| !part.is_empty()).collect()
}
