use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use crate::diagnostic::{Diagnostic, DiagnosticArgValue};
use crate::source_data::{self, SourceData};
use crate::syntax::Span;

use super::actions::{GrammarActionValue, evaluate_rule_action};
use super::expected_message;
use super::grammar::{
    CompiledGrammar, Node, ParseError, parse_source_authored_grammar, rule_usage,
    syntax_source_data,
};
use super::{
    GrammarId, GrammarProjection, GrammarRule, GrammarRuleId, ProjectionOrigin,
    RECORDS_GRAMMAR_NAME, StagedParseDriver, StagedParseOracle, StagedRegionEmission,
    expected_fragment_dump, expected_fragments_value, grammar_rule_expression_data_from_expr,
    source_span_data, staged_action_error_diagnostic, staged_expected_diagnostic,
};

const RECORDS_GRAMMAR_RESOURCE: &str = "grammars/records.arbeto";
const RECORDS_GRAMMAR_SOURCE: &str = include_str!("../../grammars/records.arbeto");

pub(super) fn parse_region(body: &str, source_offset: usize) -> StagedRegionEmission {
    let grammar = parse_source_authored_grammar(RECORDS_GRAMMAR_SOURCE);
    match grammar
        .parser()
        .parse_syntax("records-region", body, source_offset)
        .into_result()
    {
        Ok(tree) => {
            let region = tree.root().named_children().next().expect("matched region");
            emit_region(&grammar, region)
        }
        Err(error) => records_parse_error_emission(body, source_offset, error),
    }
}

fn emit_region(grammar: &CompiledGrammar, region: Node<'_>) -> StagedRegionEmission {
    let mut forms = Vec::new();
    let mut diagnostics = Vec::new();
    let mut records = Vec::new();
    for record in region
        .named_children()
        .filter(|node| node.is_rule("record-definition"))
    {
        match evaluate_rule_action(grammar, record) {
            Ok(Some(output)) => match output.value {
                GrammarActionValue::FrontendForm(form) => {
                    forms.push(form);
                    records.push(output.data);
                }
                _ => diagnostics.push(staged_expected_diagnostic(
                    record.span().into(),
                    "records",
                    expected_message("grammar.records.frontend-class-action-output"),
                )),
            },
            Ok(None) => diagnostics.push(staged_expected_diagnostic(
                record.span().into(),
                "records",
                expected_message("grammar.records.action"),
            )),
            Err(error) => diagnostics.push(staged_action_error_diagnostic(error, "records")),
        }
    }
    if records.is_empty() && diagnostics.is_empty() {
        diagnostics.push(staged_expected_diagnostic(
            region.span().into(),
            "records",
            DiagnosticArgValue::Text("`record name`".to_string()),
        ));
    }
    let (rule_counts, rule_applications) = rule_usage(region);
    StagedRegionEmission {
        forms,
        driver: StagedParseDriver::InterpretedGrammar,
        oracle: StagedParseOracle::None,
        data: SourceData::record(
            "records-region",
            vec![
                source_data::field("grammar", SourceData::symbol(RECORDS_GRAMMAR_NAME)),
                source_data::field(
                    "driver",
                    SourceData::symbol(StagedParseDriver::InterpretedGrammar.as_str()),
                ),
                source_data::field(
                    "oracle",
                    SourceData::symbol(StagedParseOracle::None.as_str()),
                ),
                source_data::field("parse-tree", syntax_source_data(region)),
                source_data::field("records", SourceData::list(records)),
            ],
        ),
        rule_counts,
        rule_applications,
        diagnostics,
    }
}

fn records_parse_error_emission(
    body: &str,
    source_offset: usize,
    error: ParseError,
) -> StagedRegionEmission {
    let diagnostic = records_parse_error_diagnostic(body, source_offset, &error);
    StagedRegionEmission {
        forms: Vec::new(),
        driver: StagedParseDriver::InterpretedGrammar,
        oracle: StagedParseOracle::None,
        data: SourceData::record(
            "records-region",
            vec![
                source_data::field("grammar", SourceData::symbol(RECORDS_GRAMMAR_NAME)),
                source_data::field(
                    "driver",
                    SourceData::symbol(StagedParseDriver::InterpretedGrammar.as_str()),
                ),
                source_data::field(
                    "oracle",
                    SourceData::symbol(StagedParseOracle::None.as_str()),
                ),
                source_data::field(
                    "parse-error",
                    SourceData::record(
                        "parse-error",
                        vec![
                            source_span_data(error.span),
                            source_data::field(
                                "expected",
                                SourceData::list(
                                    error
                                        .expected
                                        .iter()
                                        .map(|item| {
                                            SourceData::string(expected_fragment_dump(item))
                                        })
                                        .collect(),
                                ),
                            ),
                        ],
                    ),
                ),
                source_data::field("records", SourceData::list(Vec::new())),
            ],
        ),
        rule_counts: Vec::new(),
        rule_applications: Vec::new(),
        diagnostics: Vec::from([diagnostic]),
    }
}

fn records_parse_error_diagnostic(
    body: &str,
    source_offset: usize,
    error: &ParseError,
) -> Diagnostic {
    let expected = if error.expected.is_empty() {
        expected_message("grammar.expected-records")
    } else {
        expected_fragments_value(&error.expected)
    };
    staged_expected_diagnostic(
        parse_error_span(body, source_offset, error.span),
        "records",
        expected,
    )
}

fn parse_error_span(body: &str, source_offset: usize, span: arbeto::Span) -> Span {
    if span.start == span.end && span.start == source_offset {
        Span::new(source_offset, source_offset + body.len())
    } else {
        span.into()
    }
}

pub(super) fn rules(grammar: GrammarId, grammar_slug: &str) -> Vec<GrammarRule> {
    super::grammar::parse_source_rules(RECORDS_GRAMMAR_SOURCE)
        .rules
        .into_iter()
        .map(|rule| {
            let location = format!("resource:{RECORDS_GRAMMAR_RESOURCE}/{}", rule.name);
            GrammarRule {
                id: GrammarRuleId::new(grammar, rule.name),
                grammar,
                grammar_slug: grammar_slug.to_string(),
                name: rule.name.to_string(),
                expression_data: grammar_rule_expression_data_from_expr(
                    rule.name,
                    &rule.expression,
                    &rule.annotations,
                    None,
                    &location,
                ),
                expression: rule.expression,
                action: rule.action,
                projection: GrammarProjection {
                    origin: ProjectionOrigin::SourceAuthored,
                    location,
                    source_span: Some(rule.source_span.into()),
                },
            }
        })
        .collect()
}
