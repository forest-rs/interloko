//! Grammar registry, parse-trace, extension, and grammar-object dumps and explanations.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::grammar_frontend::{
    self, GrammarActivation, GrammarFrontendRegistry, GrammarParseReport, GrammarRule,
    LanguageEnvironment,
};
use crate::syntax::Span;

use super::*;

pub(super) fn dump_grammar_registry(registry: GrammarFrontendRegistry) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "grammar registry");
    let _ = writeln!(out, "environments:");
    for provider in registry.environment_providers() {
        let records = provider.records();
        let _ = write!(
            out,
            "  {} {} discovers-staged-regions={}",
            provider.environment_slug(),
            provider.environment_name(),
            provider.discovers_staged_regions()
        );
        let _ = write!(out, " stack=");
        for (index, grammar_id) in records.environment.grammar_stack.iter().enumerate() {
            if index > 0 {
                out.push_str(" -> ");
            }
            let name = records
                .grammars
                .iter()
                .find(|grammar| grammar.id == *grammar_id)
                .map_or("<unknown>", |grammar| grammar.name.as_str());
            let _ = write!(out, "{grammar_id}:{name}");
        }
        out.push('\n');
    }
    let _ = writeln!(out, "staged adapters:");
    for adapter in registry.staged_adapters() {
        let _ = writeln!(
            out,
            "  {} {} grammar={} root-rule={} provenance-rules={}",
            adapter.adapter_name(),
            adapter.grammar_name(),
            adapter.grammar_slug(),
            adapter.root_rule(),
            adapter.provenance_rule_names().join(",")
        );
    }
    out
}

pub(super) fn explain_grammar_environment(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    if object_id == "grammar-registry:session" {
        return Some(artifacts.dump_grammar_registry());
    }
    if object_id
        .strip_prefix("registered-grammar-environment:")
        .is_some()
    {
        return dump_registered_grammar_environment_object(artifacts, object_id);
    }
    if grammar_frontend::language_environment_object_id(&artifacts.grammar_parse.environment)
        == object_id
    {
        return Some(render_environment_grammar_list(
            &artifacts.grammar_parse.environment,
            &artifacts.grammar_parse.grammars,
        ));
    }
    let grammar = grammar_for_object(&artifacts.grammar_parse, object_id)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar {}",
        grammar_frontend::grammar_object_id(grammar)
    );
    let _ = writeln!(out, "name {}", grammar.name);
    let _ = writeln!(
        out,
        "extends {}",
        render_grammar_extends(&artifacts.grammar_parse, grammar)
    );
    let _ = writeln!(out, "direct-rules {}", grammar.direct_rules.len());
    let _ = writeln!(out, "effective-rules {}", grammar.effective_rules.len());
    out.push_str(&render_grammar_activation_summary(
        &artifacts.grammar_parse,
        grammar,
    ));
    Some(out)
}

pub(super) fn explain_direct_grammar_rules(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    let grammar = grammar_for_object(&artifacts.grammar_parse, object_id)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "direct grammar rules {}",
        grammar_frontend::grammar_object_id(grammar)
    );
    for rule_id in &grammar.direct_rules {
        let label = artifacts
            .grammar_parse
            .rules
            .iter()
            .find(|rule| rule.id == *rule_id)
            .map_or_else(|| rule_id.to_string(), render_direct_grammar_rule_row);
        let _ = writeln!(out, "  {label}");
    }
    Some(out)
}

pub(super) fn explain_effective_grammar_rules(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    let grammar = grammar_for_object(&artifacts.grammar_parse, object_id)?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "effective grammar rules {}",
        grammar_frontend::grammar_object_id(grammar)
    );
    for rule_id in &grammar.effective_rules {
        let label = artifacts
            .grammar_parse
            .effective_rules
            .iter()
            .find(|rule| rule.id == *rule_id)
            .map_or_else(|| rule_id.to_string(), render_effective_grammar_rule_row);
        let _ = writeln!(out, "  {label}");
    }
    Some(out)
}

pub(super) fn explain_grammar_activations(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    let mut out = String::new();
    if grammar_frontend::language_environment_object_id(&artifacts.grammar_parse.environment)
        == object_id
    {
        let _ = writeln!(out, "grammar activations {object_id}");
        for activation in &artifacts.grammar_parse.activations {
            let _ = writeln!(out, "  {}", render_grammar_activation_row(activation));
        }
        return Some(out);
    }

    let grammar = grammar_for_object(&artifacts.grammar_parse, object_id)?;
    let _ = writeln!(
        out,
        "grammar activations {}",
        grammar_frontend::grammar_object_id(grammar)
    );
    for activation in artifacts
        .grammar_parse
        .activations
        .iter()
        .filter(|activation| activation.grammar == grammar.id)
    {
        let _ = writeln!(out, "  {}", render_grammar_activation_row(activation));
    }
    Some(out)
}

pub(super) fn render_environment_grammar_list(
    environment: &LanguageEnvironment,
    grammars: &[grammar_frontend::Grammar],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "language environment grammars {}",
        grammar_frontend::language_environment_object_id(environment)
    );
    for (index, grammar_id) in environment.grammar_stack.iter().enumerate() {
        if let Some(grammar) = grammars.iter().find(|grammar| grammar.id == *grammar_id) {
            let active = if index + 1 == environment.grammar_stack.len() {
                "active"
            } else {
                "base"
            };
            let _ = writeln!(
                out,
                "  {index}: {} {} role={active} extends={}",
                grammar_frontend::grammar_object_id(grammar),
                grammar.name,
                render_grammar_extends_for_list(grammars, grammar)
            );
        } else {
            let _ = writeln!(out, "  {index}: {grammar_id} <unknown>");
        }
    }
    out
}

pub(super) fn grammar_for_object<'a>(
    report: &'a GrammarParseReport,
    object_id: &str,
) -> Option<&'a grammar_frontend::Grammar> {
    report
        .grammars
        .iter()
        .find(|grammar| grammar_frontend::grammar_object_id(grammar) == object_id)
}

pub(super) fn render_grammar_extends(
    report: &GrammarParseReport,
    grammar: &grammar_frontend::Grammar,
) -> String {
    render_grammar_extends_for_list(&report.grammars, grammar)
}

pub(super) fn render_grammar_extends_for_list(
    grammars: &[grammar_frontend::Grammar],
    grammar: &grammar_frontend::Grammar,
) -> String {
    if grammar.extends.is_empty() {
        return "none".into();
    }
    grammar
        .extends
        .iter()
        .map(|parent_id| {
            grammars
                .iter()
                .find(|parent| parent.id == *parent_id)
                .map_or_else(
                    || parent_id.to_string(),
                    |parent| format!("{}:{}", parent.id, parent.name),
                )
        })
        .collect::<Vec<_>>()
        .join(" -> ")
}

pub(super) fn render_direct_grammar_rule_row(rule: &GrammarRule) -> String {
    format!(
        "{} {} expression=\"{}\" origin={}",
        grammar_frontend::grammar_rule_object_id(rule),
        rule.name,
        rule.expression,
        rule.projection.origin
    )
}

pub(super) fn render_effective_grammar_rule_row(
    rule: &grammar_frontend::EffectiveGrammarRule,
) -> String {
    format!(
        "{} {} selected={} from={} resolution={}",
        grammar_frontend::effective_grammar_rule_object_id(rule),
        rule.name,
        rule.selected_rule,
        rule.selected_rule_grammar,
        rule.resolution.as_str()
    )
}

pub(super) fn explain_grammar_expression(artifacts: &SessionArtifacts, id: &str) -> Option<String> {
    artifacts
        .grammar_parse
        .rules
        .iter()
        .find(|rule| grammar_frontend::grammar_rule_object_id(rule) == id)
        .map(|rule| {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "grammar expression {}",
                grammar_frontend::grammar_rule_object_id(rule)
            );
            let _ = writeln!(out, "rule {}", rule.name);
            let _ = writeln!(out, "text {}", rule.expression);
            let _ = writeln!(
                out,
                "data {}",
                grammar_frontend::rule_expression_source_data(&rule.expression)
            );
            out
        })
}

pub(super) fn explain_grammar_action(artifacts: &SessionArtifacts, id: &str) -> Option<String> {
    let rule = grammar_action_rule(artifacts, id)?;
    let action = rule.action.as_ref()?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar action {}",
        grammar_frontend::grammar_action_object_id(rule)
            .unwrap_or_else(|| grammar_frontend::grammar_rule_object_id(rule))
    );
    let _ = writeln!(
        out,
        "rule {}",
        grammar_frontend::grammar_rule_object_id(rule)
    );
    let _ = writeln!(out, "name {}", action.name);
    let _ = writeln!(out, "args {}", action.args.len());
    for arg in &action.args {
        let _ = writeln!(
            out,
            "  {} {}",
            arg.name,
            grammar_action_term_label(&arg.value)
        );
    }
    let _ = writeln!(
        out,
        "data {}",
        grammar_frontend::grammar_action_source_data(action)
    );
    out.push_str(&explain_grammar_action_output(artifacts, id).unwrap_or_default());
    Some(out)
}

pub(super) fn explain_grammar_action_captures(
    artifacts: &SessionArtifacts,
    id: &str,
) -> Option<String> {
    let rule = grammar_action_rule(artifacts, id)?;
    let action = rule.action.as_ref()?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar action captures {}",
        grammar_frontend::grammar_action_object_id(rule)
            .unwrap_or_else(|| grammar_frontend::grammar_rule_object_id(rule))
    );
    let mut any = false;
    for arg in &action.args {
        match &arg.value {
            grammar_frontend::GrammarActionTerm::Capture { rule } => {
                any = true;
                let _ = writeln!(out, "  {} captures first {}", arg.name, rule);
            }
            grammar_frontend::GrammarActionTerm::CaptureAll { rule } => {
                any = true;
                let _ = writeln!(out, "  {} captures all {}", arg.name, rule);
            }
            grammar_frontend::GrammarActionTerm::Literal(_)
            | grammar_frontend::GrammarActionTerm::Bool(_) => {}
            _ => {
                any = true;
                let _ = writeln!(out, "  {} unknown-action-term", arg.name);
            }
        }
    }
    if !any {
        let _ = writeln!(out, "  <none>");
    }
    Some(out)
}

pub(super) fn explain_grammar_action_output(
    artifacts: &SessionArtifacts,
    id: &str,
) -> Option<String> {
    let rule = grammar_action_rule(artifacts, id)?;
    let action = rule.action.as_ref()?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar action output {}",
        grammar_frontend::grammar_action_object_id(rule)
            .unwrap_or_else(|| grammar_frontend::grammar_rule_object_id(rule))
    );
    let _ = writeln!(out, "action {}", action.name);
    let _ = writeln!(out, "produces {}", grammar_action_output_label(action.name));
    let _ = writeln!(out, "rule-expression {}", rule.expression);
    Some(out)
}

pub(super) fn grammar_action_rule<'a>(
    artifacts: &'a SessionArtifacts,
    id: &str,
) -> Option<&'a GrammarRule> {
    artifacts.grammar_parse.rules.iter().find(|rule| {
        rule.action.is_some()
            && (grammar_frontend::grammar_action_object_id(rule).as_deref() == Some(id)
                || grammar_frontend::grammar_rule_object_id(rule) == id)
    })
}

pub(super) fn grammar_action_term_label(term: &grammar_frontend::GrammarActionTerm) -> String {
    match term {
        grammar_frontend::GrammarActionTerm::Capture { rule } => format!("capture({rule})"),
        grammar_frontend::GrammarActionTerm::CaptureAll { rule } => {
            format!("capture-all({rule})")
        }
        grammar_frontend::GrammarActionTerm::Literal(value) => format!("literal({value:?})"),
        grammar_frontend::GrammarActionTerm::Bool(value) => value.to_string(),
        _ => "unknown-action-term".to_string(),
    }
}

pub(super) fn grammar_action_output_label(action: &str) -> &'static str {
    match action {
        "emit-class" => "frontend class form",
        "emit-slot" => "frontend slot",
        "emit-function" => "frontend function form",
        "emit-integer" | "emit-name" | "emit-call" | "fold-binary" => "frontend expression",
        "emit-argument-list" | "emit-argument-tail" => "frontend expression list",
        "emit-binary-tail" => "binary-tail helper",
        _ => "unknown structural value",
    }
}

pub(super) fn render_grammar_activation_summary(
    report: &GrammarParseReport,
    grammar: &grammar_frontend::Grammar,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "activations:");
    let mut any = false;
    for activation in report
        .activations
        .iter()
        .filter(|activation| activation.grammar == grammar.id)
    {
        any = true;
        let _ = writeln!(out, "  {}", render_grammar_activation_row(activation));
    }
    if !any {
        let _ = writeln!(out, "  <none>");
    }
    out
}

pub(super) fn render_grammar_activation_row(activation: &GrammarActivation) -> String {
    format!(
        "{} grammar={} span={}..{} root-rule={} reason=\"{}\"",
        grammar_frontend::grammar_activation_object_id(activation),
        activation.grammar_slug,
        activation.span.start,
        activation.span.end,
        activation.root_rule,
        activation.reason
    )
}

pub(super) fn frontend_emission_generated_label(
    artifacts: &SessionArtifacts,
    emission: &grammar_frontend::GrammarExtensionEmission,
) -> Option<String> {
    let form = artifacts
        .grammar_parse
        .staged_regions
        .iter()
        .find(|region| {
            region.adapter == emission.adapter
                && region.activation == emission.activation
                && region.object_slug == emission.object_slug
        })?
        .forms
        .get(emission.form_index)?;
    match &form.kind {
        grammar_frontend::FrontendFormKind::Function(function) => artifacts
            .sem
            .functions
            .iter()
            .find(|semantic_function| semantic_function.name == function.name)
            .map(|semantic_function| format!("function:f{}", semantic_function.id.0)),
        grammar_frontend::FrontendFormKind::Class(class) => artifacts
            .sem
            .classes
            .iter()
            .find(|semantic_class| semantic_class.name == class.name)
            .map(|semantic_class| format!("class:c{}", semantic_class.id.0)),
    }
}

pub(super) fn dump_grammar_extensions(artifacts: &SessionArtifacts) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "grammar extensions");
    let _ = writeln!(out, "registered:");
    for descriptor in artifacts.grammar_registry.extension_descriptors() {
        let _ = writeln!(
            out,
            "  {} {} grammar={} capabilities={} emits={} activates={:?} region={:?} end={:?}",
            grammar_frontend::grammar_extension_object_id(&descriptor),
            descriptor.grammar_name,
            descriptor.grammar_slug,
            render_extension_capabilities(&descriptor.capabilities),
            descriptor.emitted_form_kinds.join(","),
            descriptor.activation_directive,
            descriptor.region_start_directive,
            descriptor.region_end_directive
        );
        let _ = writeln!(
            out,
            "    accepts={:?} root-rule={} provenance={}",
            descriptor.accepted_region,
            descriptor.root_rule,
            descriptor.provenance_rule_names.join(",")
        );
    }
    let _ = writeln!(out, "activations:");
    for activation in &artifacts.grammar_parse.extension_activations {
        let _ = writeln!(
            out,
            "  {} adapter={} activation={} grammar={} directive={}..{} marker={}..{} end={}..{} span={}..{} capabilities={} emitted-forms={}",
            grammar_frontend::grammar_extension_activation_object_id(activation),
            activation.adapter,
            activation.activation,
            activation.grammar,
            activation.activation_directive.start,
            activation.activation_directive.end,
            activation.start_marker.start,
            activation.start_marker.end,
            activation.end_marker.start,
            activation.end_marker.end,
            activation.source_span.start,
            activation.source_span.end,
            render_extension_capabilities(&activation.capabilities),
            activation.emitted_form_count
        );
    }
    let _ = writeln!(out, "emissions:");
    for emission in &artifacts.grammar_parse.extension_emissions {
        let generated = frontend_emission_generated_label(artifacts, emission)
            .unwrap_or_else(|| "none".to_string());
        let _ = writeln!(
            out,
            "  {} adapter={} activation={} kind={} span={}..{} generated={} data={}",
            grammar_frontend::grammar_extension_emission_object_id(emission),
            emission.adapter,
            emission.activation,
            emission.form_kind,
            emission.source_span.start,
            emission.source_span.end,
            generated,
            emission.data
        );
    }
    let _ = writeln!(out, "provenance:");
    for provenance in &artifacts.grammar_parse.extension_provenance {
        let _ = writeln!(
            out,
            "  {} adapter={} activation={} grammar={} rule={} rule-name={} nodes={}",
            grammar_frontend::grammar_extension_provenance_object_id(provenance),
            provenance.adapter,
            provenance.activation,
            provenance.grammar,
            provenance.rule,
            provenance.rule_name,
            provenance.node_count
        );
    }
    out
}

pub(super) fn explain_grammar_extension(artifacts: &SessionArtifacts, id: &str) -> Option<String> {
    artifacts
        .grammar_registry
        .extension_descriptors()
        .into_iter()
        .find(|descriptor| grammar_frontend::grammar_extension_object_id(descriptor) == id)
        .or_else(|| {
            id.strip_prefix("staged-grammar-adapter:")
                .and_then(|name| artifacts.grammar_registry.extension_descriptor(name))
        })
        .map(explain_grammar_extension_descriptor)
        .or_else(|| {
            artifacts
                .grammar_parse
                .extension_activations
                .iter()
                .find(|activation| {
                    grammar_frontend::grammar_extension_activation_object_id(activation) == id
                })
                .map(explain_grammar_extension_activation)
        })
        .or_else(|| {
            artifacts
                .grammar_parse
                .extension_emissions
                .iter()
                .find(|emission| {
                    grammar_frontend::grammar_extension_emission_object_id(emission) == id
                })
                .map(|emission| explain_grammar_extension_emission(artifacts, emission))
        })
        .or_else(|| {
            artifacts
                .grammar_parse
                .extension_provenance
                .iter()
                .find(|provenance| {
                    grammar_frontend::grammar_extension_provenance_object_id(provenance) == id
                })
                .map(explain_grammar_extension_provenance)
        })
}

pub(super) fn explain_grammar_extension_descriptor(
    descriptor: grammar_frontend::GrammarExtensionDescriptor,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar extension {}",
        grammar_frontend::grammar_extension_object_id(&descriptor)
    );
    let _ = writeln!(out, "adapter {}", descriptor.adapter);
    let _ = writeln!(
        out,
        "grammar {} {}",
        descriptor.grammar_slug, descriptor.grammar_name
    );
    let _ = writeln!(
        out,
        "activation-directive {:?}",
        descriptor.activation_directive
    );
    let _ = writeln!(
        out,
        "region-start-directive {:?}",
        descriptor.region_start_directive
    );
    let _ = writeln!(
        out,
        "region-end-directive {:?}",
        descriptor.region_end_directive
    );
    let _ = writeln!(out, "accepted-region {:?}", descriptor.accepted_region);
    let _ = writeln!(out, "root-rule {}", descriptor.root_rule);
    let _ = writeln!(out, "emits {}", descriptor.emitted_form_kinds.join(","));
    let _ = writeln!(
        out,
        "provenance {}",
        descriptor.provenance_rule_names.join(",")
    );
    let _ = writeln!(
        out,
        "capabilities {}",
        render_extension_capabilities(&descriptor.capabilities)
    );
    out
}

pub(super) fn explain_grammar_extension_activation(
    activation: &grammar_frontend::GrammarExtensionActivation,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar extension activation {}",
        grammar_frontend::grammar_extension_activation_object_id(activation)
    );
    let _ = writeln!(out, "adapter {}", activation.adapter);
    let _ = writeln!(out, "activation {}", activation.activation);
    let _ = writeln!(
        out,
        "grammar {} {}",
        activation.grammar, activation.grammar_slug
    );
    let _ = writeln!(
        out,
        "activation-directive {}..{}",
        activation.activation_directive.start, activation.activation_directive.end
    );
    let _ = writeln!(
        out,
        "region-marker {}..{}",
        activation.start_marker.start, activation.start_marker.end
    );
    let _ = writeln!(
        out,
        "region-end {}..{}",
        activation.end_marker.start, activation.end_marker.end
    );
    let _ = writeln!(
        out,
        "source-span {}..{}",
        activation.source_span.start, activation.source_span.end
    );
    let _ = writeln!(
        out,
        "capabilities {}",
        render_extension_capabilities(&activation.capabilities)
    );
    let _ = writeln!(out, "emitted-forms {}", activation.emitted_form_count);
    out
}

pub(super) fn explain_grammar_extension_emission(
    artifacts: &SessionArtifacts,
    emission: &grammar_frontend::GrammarExtensionEmission,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar extension emission {}",
        grammar_frontend::grammar_extension_emission_object_id(emission)
    );
    let _ = writeln!(out, "adapter {}", emission.adapter);
    let _ = writeln!(out, "activation {}", emission.activation);
    let _ = writeln!(out, "form-index {}", emission.form_index);
    let _ = writeln!(out, "form-kind {}", emission.form_kind);
    let _ = writeln!(
        out,
        "generated {}",
        frontend_emission_generated_label(artifacts, emission)
            .unwrap_or_else(|| "none".to_string())
    );
    let _ = writeln!(
        out,
        "source-span {}..{}",
        emission.source_span.start, emission.source_span.end
    );
    let _ = writeln!(out, "data {}", emission.data);
    out
}

pub(super) fn explain_grammar_extension_provenance(
    provenance: &grammar_frontend::GrammarExtensionProvenance,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar extension provenance {}",
        grammar_frontend::grammar_extension_provenance_object_id(provenance)
    );
    let _ = writeln!(out, "adapter {}", provenance.adapter);
    let _ = writeln!(out, "activation {}", provenance.activation);
    let _ = writeln!(out, "grammar {}", provenance.grammar);
    let _ = writeln!(out, "rule {}", provenance.rule);
    let _ = writeln!(out, "rule-name {}", provenance.rule_name);
    let _ = writeln!(out, "nodes {}", provenance.node_count);
    out
}

pub(super) fn render_extension_capabilities(
    capabilities: &[grammar_frontend::GrammarExtensionCapability],
) -> String {
    capabilities
        .iter()
        .map(|capability| capability.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn dump_grammar_stack(report: &GrammarParseReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar stack environment={} ({})",
        report.environment.id, report.environment.name
    );
    for (index, grammar_id) in report.grammar_stack.grammars.iter().enumerate() {
        let name = report
            .grammars
            .iter()
            .find(|grammar| grammar.id == *grammar_id)
            .map_or("<unknown>", |grammar| grammar.name.as_str());
        let _ = writeln!(out, "  {index}: {grammar_id} {name}");
    }
    out
}

pub(super) fn dump_parse_trace(report: &GrammarParseReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "parse trace {} provenance={}",
        report.source_file, report.provenance.id
    );
    let _ = writeln!(
        out,
        "environment {} {}",
        report.environment.id, report.environment.name
    );
    let _ = write!(out, "stack");
    for grammar_id in &report.grammar_stack.grammars {
        let name = report
            .grammars
            .iter()
            .find(|grammar| grammar.id == *grammar_id)
            .map_or("<unknown>", |grammar| grammar.name.as_str());
        let _ = write!(out, " {grammar_id}:{name}");
    }
    out.push('\n');
    let metrics = report.frontend_parse.parse_metrics;
    let _ = writeln!(
        out,
        "parser metrics rule-attempts={} memo-hits={} memo-misses={} memo-entries={}",
        metrics.rule_attempts, metrics.memo_hits, metrics.memo_misses, metrics.memo_entries
    );
    let _ = writeln!(out, "activations:");
    for activation in &report.activations {
        let _ = writeln!(
            out,
            "  {} grammar={} span={}..{} root-rule={} reason=\"{}\"",
            activation.id,
            activation.grammar,
            activation.span.start,
            activation.span.end,
            activation.root_rule,
            activation.reason
        );
    }
    let _ = writeln!(out, "staged regions:");
    for region in &report.staged_regions {
        let _ = writeln!(
            out,
            "  {} adapter={} activation={} grammar={} driver={} oracle={} directive={}..{} span={}..{} forms={}",
            grammar_frontend::staged_parse_region_object_id(region),
            region.adapter,
            region.activation,
            region.grammar,
            region.driver.as_str(),
            region.oracle.as_str(),
            region.activation_directive.start,
            region.activation_directive.end,
            region.source_span.start,
            region.source_span.end,
            region.forms_data
        );
        let _ = writeln!(out, "    materialized={:?}", region.materialized_source);
        let _ = writeln!(out, "    data={}", region.data);
    }
    let _ = writeln!(out, "extension activations:");
    for activation in &report.extension_activations {
        let _ = writeln!(
            out,
            "  {} adapter={} directive={}..{} marker={}..{} span={}..{} capabilities={} emitted-forms={}",
            grammar_frontend::grammar_extension_activation_object_id(activation),
            activation.adapter,
            activation.activation_directive.start,
            activation.activation_directive.end,
            activation.start_marker.start,
            activation.start_marker.end,
            activation.source_span.start,
            activation.source_span.end,
            render_extension_capabilities(&activation.capabilities),
            activation.emitted_form_count
        );
    }
    let _ = writeln!(out, "extension emissions:");
    for emission in &report.extension_emissions {
        let _ = writeln!(
            out,
            "  {} kind={} span={}..{} data={}",
            grammar_frontend::grammar_extension_emission_object_id(emission),
            emission.form_kind,
            emission.source_span.start,
            emission.source_span.end,
            emission.data
        );
    }
    let _ = writeln!(out, "extension provenance:");
    for provenance in &report.extension_provenance {
        let _ = writeln!(
            out,
            "  {} rule={} nodes={}",
            grammar_frontend::grammar_extension_provenance_object_id(provenance),
            provenance.rule_name,
            provenance.node_count
        );
    }
    let _ = writeln!(out, "rule provenance:");
    for rule in &report.provenance.rules {
        if rule.node_count > 0 {
            let _ = writeln!(
                out,
                "  {} {} nodes={}",
                rule.rule, rule.rule_name, rule.node_count
            );
        }
    }
    let _ = writeln!(out, "rule applications:");
    for application in &report.provenance.applications {
        let _ = writeln!(
            out,
            "  activation={} grammar={} rule={} rule-name={} span={}..{}",
            application.activation,
            application.grammar,
            application.rule,
            application.rule_name,
            application.span.start,
            application.span.end
        );
    }
    let _ = writeln!(out, "diagnostics:");
    for fact in &report.grammar_diagnostics {
        let _ = writeln!(
            out,
            "  d{} code={} grammar={} activation={} rule={} rule-name={} context={} application-span={} span={}..{} unexpected={} expected={}",
            fact.diagnostic_index,
            fact.code.as_str(),
            fact.grammar,
            fact.activation,
            fact.rule,
            fact.rule_name,
            fact.context.as_str(),
            render_optional_span(fact.application_span),
            fact.span.start,
            fact.span.end,
            grammar_unexpected_label(fact.unexpected_fragment.as_deref()),
            grammar_expected_label(fact.expected_fragment.as_deref())
        );
    }
    out
}

pub(super) fn dump_parser_shadow_report(report: &GrammarParseReport) -> String {
    let shadow = grammar_frontend::parser_shadow_report(report);
    let mut out = String::new();
    let _ = writeln!(out, "parser shadow status={}", shadow.status.as_str());
    let _ = writeln!(out, "primary:");
    write_parser_product_summary(&mut out, &shadow.primary);
    let _ = writeln!(out, "oracle:");
    if let Some(oracle) = &shadow.oracle {
        write_parser_product_summary(&mut out, oracle);
    } else {
        let _ = writeln!(out, "  <unavailable>");
    }
    let _ = writeln!(out, "divergences:");
    if shadow.divergences.is_empty() {
        let _ = writeln!(out, "  <none>");
    } else {
        for divergence in &shadow.divergences {
            let _ = writeln!(
                out,
                "  {} primary={} oracle={}",
                divergence.field, divergence.primary, divergence.oracle
            );
        }
    }
    out
}

pub(super) fn write_parser_product_summary(
    out: &mut String,
    summary: &grammar_frontend::ParserProductSummary,
) {
    let _ = writeln!(out, "  implementation {}", summary.implementation);
    let _ = writeln!(out, "  normalized-nodes {}", summary.cst_node_count);
    let _ = writeln!(out, "  top-level-nodes {}", summary.top_level_node_count);
    let _ = writeln!(
        out,
        "  top-level-signature {}",
        if summary.top_level_signature.is_empty() {
            "<empty>"
        } else {
            summary.top_level_signature.as_str()
        }
    );
    let _ = writeln!(out, "  diagnostics {}", summary.diagnostic_count);
    let _ = writeln!(
        out,
        "  rule-applications {}",
        summary.rule_application_count
    );
}

pub(super) fn grammar_expected_label(expected: Option<&str>) -> String {
    expected.map_or_else(|| "none".into(), |value| format!("{value:?}"))
}

pub(super) fn grammar_unexpected_label(unexpected: Option<&str>) -> String {
    unexpected.map_or_else(|| "none".into(), |value| format!("{value:?}"))
}

pub(super) fn render_optional_span(span: Option<Span>) -> String {
    span.map_or_else(
        || "none".into(),
        |span| format!("{}..{}", span.start, span.end),
    )
}

pub(super) fn explain_grammar_rule(rule: &GrammarRule) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "grammar rule {}",
        grammar_frontend::grammar_rule_object_id(rule)
    );
    let _ = writeln!(out, "id {}", rule.id);
    let _ = writeln!(out, "name {}", rule.name);
    let _ = writeln!(out, "grammar {}", rule.grammar);
    let _ = writeln!(out, "origin {}", rule.projection.origin);
    let _ = writeln!(out, "location {}", rule.projection.location);
    let _ = writeln!(out, "expression {}", rule.expression);
    let _ = writeln!(out, "source-data {}", rule.expression_data);
    if let Some(span) = rule.projection.source_span {
        let _ = writeln!(out, "source-span {}..{}", span.start, span.end);
    } else {
        let _ = writeln!(out, "source-span none");
    }
    out
}

pub(super) fn explain_effective_grammar_rule(
    rule: &grammar_frontend::EffectiveGrammarRule,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "effective grammar rule {}",
        grammar_frontend::effective_grammar_rule_object_id(rule)
    );
    let _ = writeln!(out, "id {}", rule.id);
    let _ = writeln!(out, "name {}", rule.name);
    let _ = writeln!(out, "grammar {}", rule.grammar);
    let _ = writeln!(out, "selected-rule {}", rule.selected_rule);
    let _ = writeln!(out, "selected-rule-grammar {}", rule.selected_rule_grammar);
    let _ = writeln!(out, "resolution {}", rule.resolution.as_str());
    if let Some(overridden_rule) = rule.overridden_rule {
        let _ = writeln!(out, "overridden-rule {overridden_rule}");
    } else {
        let _ = writeln!(out, "overridden-rule none");
    }
    out
}

pub(super) fn grammar_stack_label(report: &GrammarParseReport) -> String {
    let mut out = String::from("[");
    for (index, grammar_id) in report.grammar_stack.grammars.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let _ = write!(out, "{grammar_id}");
    }
    out.push(']');
    out
}

pub(super) fn dump_grammar_mop_environment_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> Option<String> {
    match object.kind {
        EnvironmentKind::GrammarRegistry => Some(artifacts.dump_grammar_registry()),
        EnvironmentKind::RegisteredGrammarEnvironment => {
            dump_registered_grammar_environment_object(artifacts, object.id.as_str())
        }
        EnvironmentKind::StagedGrammarAdapter
        | EnvironmentKind::GrammarExtension
        | EnvironmentKind::GrammarExtensionActivation
        | EnvironmentKind::GrammarExtensionEmission
        | EnvironmentKind::GrammarExtensionProvenance => {
            artifacts.explain_grammar_extension(object.id.as_str())
        }
        EnvironmentKind::LanguageEnvironment => {
            dump_language_environment_object(artifacts, object.id.as_str())
        }
        EnvironmentKind::Grammar => dump_grammar_object(artifacts, object.id.as_str()),
        EnvironmentKind::GrammarPackage => dump_grammar_package_object(artifacts, object),
        EnvironmentKind::GrammarResource => dump_grammar_resource_object(artifacts, object),
        EnvironmentKind::GrammarRule | EnvironmentKind::EffectiveGrammarRule => {
            artifacts.explain_grammar_rule(object.id.as_str())
        }
        EnvironmentKind::GrammarAction => artifacts.explain_grammar_action(object.id.as_str()),
        EnvironmentKind::GrammarActivation => {
            dump_grammar_activation_object(artifacts, object.id.as_str())
        }
        EnvironmentKind::StagedRegion => dump_staged_region_object(artifacts, object.id.as_str()),
        _ => None,
    }
}

pub(super) fn dump_registered_grammar_environment_object(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    let slug = object_id.strip_prefix("registered-grammar-environment:")?;
    let provider = artifacts
        .grammar_registry
        .environment_providers()
        .iter()
        .find(|provider| provider.environment_slug() == slug)?;
    let records = provider.records();
    let mut out = String::new();
    let _ = writeln!(out, "registered grammar environment {object_id}");
    let _ = writeln!(out, "slug {}", provider.environment_slug());
    let _ = writeln!(out, "name {}", provider.environment_name());
    let _ = writeln!(
        out,
        "discovers-staged-regions {}",
        provider.discovers_staged_regions()
    );
    let _ = writeln!(out, "grammar-stack:");
    for grammar_id in &records.environment.grammar_stack {
        let name = records
            .grammars
            .iter()
            .find(|grammar| grammar.id == *grammar_id)
            .map_or("<unknown>", |grammar| grammar.name.as_str());
        let _ = writeln!(out, "  {grammar_id} {name}");
    }
    Some(out)
}

pub(super) fn dump_language_environment_object(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    if grammar_frontend::language_environment_object_id(&artifacts.grammar_parse.environment)
        != object_id
    {
        return None;
    }

    let environment = &artifacts.grammar_parse.environment;
    let mut out = String::new();
    let _ = writeln!(out, "language environment {object_id}");
    let _ = writeln!(out, "id {}", environment.id);
    let _ = writeln!(out, "name {}", environment.name);
    let _ = writeln!(
        out,
        "discovers-staged-regions {}",
        !artifacts.grammar_parse.staged_regions.is_empty()
            || environment.slug == grammar_frontend::STAGED_LOKO_ENVIRONMENT_SLUG
            || environment.slug == grammar_frontend::BASE_LOKO_ENVIRONMENT_SLUG
    );
    let _ = writeln!(out, "grammar-stack:");
    for grammar_id in &environment.grammar_stack {
        let name = artifacts
            .grammar_parse
            .grammars
            .iter()
            .find(|grammar| grammar.id == *grammar_id)
            .map_or("<unknown>", |grammar| grammar.name.as_str());
        let _ = writeln!(out, "  {grammar_id} {name}");
    }
    let _ = writeln!(out, "available-grammars:");
    out.push_str(&render_environment_grammar_list(
        environment,
        &artifacts.grammar_parse.grammars,
    ));
    let _ = writeln!(out, "activations:");
    for activation in &artifacts.grammar_parse.activations {
        let _ = writeln!(out, "  {}", render_grammar_activation_row(activation));
    }
    Some(out)
}

pub(super) fn dump_grammar_object(artifacts: &SessionArtifacts, object_id: &str) -> Option<String> {
    let grammar = artifacts
        .grammar_parse
        .grammars
        .iter()
        .find(|grammar| grammar_frontend::grammar_object_id(grammar) == object_id)?;
    let mut out = String::new();
    let _ = writeln!(out, "grammar {object_id}");
    let _ = writeln!(out, "id {}", grammar.id);
    let _ = writeln!(out, "name {}", grammar.name);
    let _ = writeln!(
        out,
        "extends {}",
        render_grammar_extends(&artifacts.grammar_parse, grammar)
    );
    let _ = writeln!(out, "direct-rules:");
    for rule in &grammar.direct_rules {
        let label = artifacts
            .grammar_parse
            .rules
            .iter()
            .find(|direct_rule| direct_rule.id == *rule)
            .map_or_else(
                || rule.to_string(),
                grammar_frontend::grammar_rule_object_id,
            );
        let _ = writeln!(out, "  {label}");
    }
    let _ = writeln!(out, "effective-rules:");
    for rule in &grammar.effective_rules {
        let label = artifacts
            .grammar_parse
            .effective_rules
            .iter()
            .find(|effective_rule| effective_rule.id == *rule)
            .map_or_else(
                || rule.to_string(),
                grammar_frontend::effective_grammar_rule_object_id,
            );
        let _ = writeln!(out, "  {label}");
    }
    out.push_str(&render_grammar_activation_summary(
        &artifacts.grammar_parse,
        grammar,
    ));
    Some(out)
}

pub(super) fn dump_grammar_package_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> Option<String> {
    let grammar = artifacts
        .grammar_parse
        .grammars
        .iter()
        .find(|grammar| grammar_package_object_id(grammar) == object.id.as_str())?;
    let mut out = String::new();
    let _ = writeln!(out, "grammar package {}", object.id);
    let _ = writeln!(out, "grammar {}", grammar.id);
    let _ = writeln!(out, "resources:");
    for resource in grammar_resource_paths(artifacts, grammar) {
        let _ = writeln!(out, "  {}", grammar_resource_object_id(grammar, &resource));
    }
    let _ = writeln!(out, "actions:");
    for rule in artifacts
        .grammar_parse
        .rules
        .iter()
        .filter(|rule| rule.grammar == grammar.id && rule.action.is_some())
    {
        if let Some(action_id) = grammar_frontend::grammar_action_object_id(rule) {
            let _ = writeln!(out, "  {action_id}");
        }
    }
    Some(out)
}

pub(super) fn dump_grammar_resource_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> Option<String> {
    let (grammar_slug, resource) = object
        .id
        .as_str()
        .strip_prefix("grammar-resource:")?
        .split_once('/')?;
    let grammar = artifacts
        .grammar_parse
        .grammars
        .iter()
        .find(|grammar| grammar.slug == grammar_slug)?;
    let mut out = String::new();
    let _ = writeln!(out, "grammar resource {}", object.id);
    let _ = writeln!(out, "grammar {}", grammar.id);
    let _ = writeln!(out, "resource {resource}");
    let _ = writeln!(out, "rules:");
    for rule in artifacts.grammar_parse.rules.iter().filter(|rule| {
        rule.grammar == grammar.id && grammar_rule_resource_path(rule).as_deref() == Some(resource)
    }) {
        let _ = writeln!(out, "  {}", grammar_frontend::grammar_rule_object_id(rule));
    }
    Some(out)
}

pub(super) fn dump_grammar_activation_object(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    let activation = artifacts
        .grammar_parse
        .activations
        .iter()
        .find(|activation| {
            grammar_frontend::grammar_activation_object_id(activation) == object_id
        })?;
    let mut out = String::new();
    let _ = writeln!(out, "grammar activation {object_id}");
    let _ = writeln!(out, "id {}", activation.id);
    let _ = writeln!(out, "environment {}", activation.environment);
    let _ = writeln!(
        out,
        "grammar {} {}",
        activation.grammar, activation.grammar_slug
    );
    if let Some(grammar) = artifacts
        .grammar_parse
        .grammars
        .iter()
        .find(|grammar| grammar.id == activation.grammar)
    {
        let _ = writeln!(
            out,
            "grammar-object {}",
            grammar_frontend::grammar_object_id(grammar)
        );
        let _ = writeln!(
            out,
            "extends {}",
            render_grammar_extends(&artifacts.grammar_parse, grammar)
        );
    }
    let _ = writeln!(
        out,
        "span {}..{}",
        activation.span.start, activation.span.end
    );
    let _ = writeln!(out, "root-rule {}", activation.root_rule);
    let _ = writeln!(out, "reason {}", activation.reason);
    Some(out)
}

pub(super) fn dump_staged_region_object(
    artifacts: &SessionArtifacts,
    object_id: &str,
) -> Option<String> {
    let region = artifacts
        .grammar_parse
        .staged_regions
        .iter()
        .find(|region| grammar_frontend::staged_parse_region_object_id(region) == object_id)?;
    let mut out = String::new();
    let _ = writeln!(out, "staged region {object_id}");
    let _ = writeln!(out, "adapter {}", region.adapter);
    let _ = writeln!(out, "activation {}", region.activation);
    let _ = writeln!(out, "grammar {} {}", region.grammar, region.grammar_slug);
    let _ = writeln!(out, "driver {}", region.driver.as_str());
    let _ = writeln!(out, "oracle {}", region.oracle.as_str());
    let _ = writeln!(
        out,
        "activation-directive {}..{}",
        region.activation_directive.start, region.activation_directive.end
    );
    let _ = writeln!(
        out,
        "source-span {}..{}",
        region.source_span.start, region.source_span.end
    );
    let _ = writeln!(out, "forms {}", region.forms_data);
    let _ = writeln!(out, "materialized {}", region.materialized_source);
    let _ = writeln!(out, "data {}", region.data);
    Some(out)
}

impl SessionArtifacts {
    /// Dumps the resolved grammar stack.
    #[must_use]
    pub fn dump_grammar_stack(&self) -> String {
        dump_grammar_stack(&self.grammar_parse)
    }

    /// Dumps the registered language environments and staged grammar adapters.
    #[must_use]
    pub fn dump_grammar_registry(&self) -> String {
        dump_grammar_registry(self.grammar_registry)
    }

    /// Dumps registered grammar extension descriptors and concrete use records.
    #[must_use]
    pub fn dump_grammar_extensions(&self) -> String {
        dump_grammar_extensions(self)
    }

    /// Dumps parse provenance and grammar activations.
    #[must_use]
    pub fn dump_parse_trace(&self) -> String {
        dump_parse_trace(&self.grammar_parse)
    }

    /// Dumps the parser shadow report for this compile.
    #[must_use]
    pub fn dump_parser_shadow_report(&self) -> String {
        dump_parser_shadow_report(&self.grammar_parse)
    }

    /// Explains a staged grammar extension environment object id.
    #[must_use]
    pub fn explain_grammar_extension(&self, id: &str) -> Option<String> {
        explain_grammar_extension(self, id)
    }

    /// Explains the grammars owned by a language environment or one grammar.
    #[must_use]
    pub fn explain_grammar_environment(&self, id: &str) -> Option<String> {
        explain_grammar_environment(self, id)
    }

    /// Explains direct rules projected by one grammar.
    #[must_use]
    pub fn explain_direct_grammar_rules(&self, id: &str) -> Option<String> {
        explain_direct_grammar_rules(self, id)
    }

    /// Explains effective rules resolved for one grammar.
    #[must_use]
    pub fn explain_effective_grammar_rules(&self, id: &str) -> Option<String> {
        explain_effective_grammar_rules(self, id)
    }

    /// Explains grammar activations for a language environment or grammar.
    #[must_use]
    pub fn explain_grammar_activations(&self, id: &str) -> Option<String> {
        explain_grammar_activations(self, id)
    }

    /// Explains a grammar rule environment object id.
    #[must_use]
    pub fn explain_grammar_rule(&self, id: &str) -> Option<String> {
        self.grammar_parse
            .rules
            .iter()
            .find(|rule| grammar_frontend::grammar_rule_object_id(rule) == id)
            .map(explain_grammar_rule)
            .or_else(|| {
                self.grammar_parse
                    .effective_rules
                    .iter()
                    .find(|rule| grammar_frontend::effective_grammar_rule_object_id(rule) == id)
                    .map(explain_effective_grammar_rule)
            })
    }

    /// Explains the structured expression for a grammar rule object id.
    #[must_use]
    pub fn explain_grammar_expression(&self, id: &str) -> Option<String> {
        explain_grammar_expression(self, id)
    }

    /// Explains a grammar action object or the action attached to a rule.
    #[must_use]
    pub fn explain_grammar_action(&self, id: &str) -> Option<String> {
        explain_grammar_action(self, id)
    }

    /// Explains captures consumed by a grammar action object or rule.
    #[must_use]
    pub fn explain_grammar_action_captures(&self, id: &str) -> Option<String> {
        explain_grammar_action_captures(self, id)
    }

    /// Explains the output shape produced by a grammar action object or rule.
    #[must_use]
    pub fn explain_grammar_action_output(&self, id: &str) -> Option<String> {
        explain_grammar_action_output(self, id)
    }
}
