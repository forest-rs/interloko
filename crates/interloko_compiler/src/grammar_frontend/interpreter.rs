use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

pub(super) type InterpretedParse<'s> = arbeto::Parse<'static, 's>;
pub(super) type InterpretedParseError = arbeto::ParseError<'static>;
pub(super) type InterpretedRuleNode<'s> = arbeto::RuleNode<'static, 's>;
pub(super) type SourceAuthoredRule = arbeto::SourceAuthoredRule<'static>;
pub(super) type CompiledGrammar = arbeto::CompiledGrammar<'static>;

use crate::source_data::{self, SourceData};

use super::{StagedRuleApplication, StagedRuleCount, source_span_data};

pub(super) const BASE_LOKO_GRAMMAR_SOURCE: &str = include_str!("../../grammars/base_loko.arbeto");
pub(super) const DERIVED_HOST_GRAMMAR_SOURCE: &str =
    include_str!("../../grammars/derived_host.arbeto");

const LOKO_RESERVED_WORDS: &[&str] = &[
    "define",
    "function",
    "class",
    "slot",
    "constant",
    "generic",
    "method",
    "let",
    "if",
    "elseif",
    "else",
    "unless",
    "case",
    "otherwise",
    "select",
    "handle",
    "with",
    "restart",
    "when",
    "block",
    "cleanup",
    "exception",
    "begin",
    "while",
    "until",
    "for",
    "end",
];

fn apply_loko_reserved_words(rules: Vec<SourceAuthoredRule>) -> Vec<SourceAuthoredRule> {
    rules
        .into_iter()
        .map(|rule| {
            if rule.name == "name" {
                rule.with_excluded_text(LOKO_RESERVED_WORDS.to_vec())
            } else {
                rule
            }
        })
        .collect()
}

pub(super) fn parse_source_rules(source: &'static str) -> arbeto::ParsedGrammarSource<'static> {
    let mut parsed = arbeto::parse_grammar_source_full(source);
    assert!(
        parsed.diagnostics.is_empty(),
        "compiler-owned grammar produced source diagnostics: {:?}",
        parsed.diagnostics,
    );
    parsed.rules = apply_loko_reserved_words(parsed.rules);
    parsed
}

pub(super) fn parse_source_authored_grammar(source: &'static str) -> CompiledGrammar {
    let parsed = parse_source_rules(source);
    let rules = parsed.rules;
    match parsed.header.name {
        Some(name) => CompiledGrammar::compile_named(name, rules),
        None => CompiledGrammar::compile(rules),
    }
}

/// Compiles the base-loko grammar from source.
///
/// Reserved-word exclusions are applied to the `name` rule before
/// compilation so identifier matches don't accept Loko keywords as
/// names. The result is fresh per call; callers that parse many files
/// should compile once and reuse the returned grammar.
pub(super) fn compile_base_loko_grammar() -> CompiledGrammar {
    parse_source_authored_grammar(BASE_LOKO_GRAMMAR_SOURCE)
}

pub(super) const MATCH_FORM_SOURCE: &str = include_str!("../../grammars/match_form.arbeto");
pub(super) const BRACE_CALL_SOURCE: &str = include_str!("../../grammars/brace_call.arbeto");

/// The host picks priority subject to each layer's declared dependencies.
/// The environment contributes its own named entry layer last.
pub(super) fn compile_loko_layers(
    layers: impl IntoIterator<Item = &'static str>,
) -> CompiledGrammar {
    let sources = layers
        .into_iter()
        .chain([DERIVED_HOST_GRAMMAR_SOURCE])
        .map(parse_source_rules);
    CompiledGrammar::compose(parse_source_rules(BASE_LOKO_GRAMMAR_SOURCE), sources)
        .expect("built-in Loko grammar layers must compose")
}

pub(super) fn interpret_region_result<'s>(
    grammar: &CompiledGrammar,
    root_rule: &'static str,
    source: &'s str,
    source_offset: usize,
) -> Result<InterpretedParse<'s>, InterpretedParseError> {
    arbeto::interpret_region_compiled(grammar, root_rule, source, source_offset)
}

pub(super) fn interpret_rule_error(
    grammar: &CompiledGrammar,
    rule_name: &'static str,
    source: &str,
    position: usize,
    source_offset: usize,
) -> InterpretedParseError {
    arbeto::interpret_rule_error_compiled(grammar, rule_name, source, position, source_offset)
}

pub(super) fn syntax_source_data(node: arbeto::SyntaxCursor<'_, '_, '_>) -> SourceData {
    let children = node
        .children()
        .filter(|child| !matches!(child.element().kind, arbeto::RuleNodeKind::Trivia { .. }))
        .map(syntax_source_data)
        .collect();
    rule_source_data(node.element(), children)
}

pub(super) fn interpreted_rule_node_source_data(node: &InterpretedRuleNode<'_>) -> SourceData {
    let children = node
        .children
        .iter()
        .map(interpreted_rule_node_source_data)
        .collect();
    rule_source_data(
        arbeto::SyntaxElement {
            kind: node.kind,
            span: node.span,
            text: node.text,
            binding_name: node.binding_name,
            alternative_name: node.alternative_name,
            origin: None,
        },
        children,
    )
}

fn rule_source_data(node: arbeto::SyntaxElement<'_, '_>, children: Vec<SourceData>) -> SourceData {
    let mut fields = vec![
        source_data::field("role", SourceData::symbol(node.kind.role().as_str())),
        source_span_data(node.span),
        source_data::field("text", SourceData::string(node.text)),
    ];
    if let Some(binding) = node.binding_name {
        fields.push(source_data::field("binding", SourceData::symbol(binding)));
    }
    if let Some(label) = node.alternative_name {
        fields.push(source_data::field("alternative", SourceData::symbol(label)));
    }
    match node.kind {
        arbeto::RuleNodeKind::Rule { name, .. } => {
            fields.push(source_data::field("rule", SourceData::symbol(name)));
        }
        arbeto::RuleNodeKind::Literal { value } => {
            fields.push(source_data::field("literal", SourceData::string(value)));
        }
        arbeto::RuleNodeKind::CharacterClass { value } => {
            fields.push(source_data::field(
                "character-class",
                SourceData::string(value),
            ));
        }
        arbeto::RuleNodeKind::OpaqueRegion { delimiter } => {
            fields.push(source_data::field(
                "opaque-delimiter",
                SourceData::string(delimiter),
            ));
        }
        _ => {}
    }
    fields.push(source_data::field("children", SourceData::list(children)));
    SourceData::record("rule-node", fields)
}

pub(super) fn interpreted_rule_counts(root: &InterpretedRuleNode<'_>) -> Vec<StagedRuleCount> {
    arbeto::named_rule_counts(root)
        .into_iter()
        .filter_map(|count| {
            Some(StagedRuleCount {
                rule_name: count.rule_name()?.to_string(),
                node_count: count.node_count,
            })
        })
        .collect()
}

pub(super) fn interpreted_rule_applications(
    root: &InterpretedRuleNode<'_>,
) -> Vec<StagedRuleApplication> {
    root.walk()
        .filter_map(|node| {
            Some(StagedRuleApplication {
                rule_name: node.name()?.to_string(),
                span: node.span.into(),
            })
        })
        .collect()
}
