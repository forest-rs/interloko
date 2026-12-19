use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use arbeto::{GrammarAction, GrammarActionTerm};

use crate::diagnostic::{DiagnosticArg, DiagnosticArgValue, DiagnosticMessage};
use crate::source_data::{self, SourceData};
use crate::syntax::Span;

use super::{
    FrontendBinaryOp, FrontendExpression, FrontendForm, FrontendSlot, expected_message,
    frontend_expression_source_data, frontend_form_source_data, frontend_slot_source_data,
    grammar_action_source_data,
    interpreter::{CompiledGrammar, InterpretedRuleNode},
    source_span_data, valid_calculator_function_name, valid_record_field_name,
    valid_record_type_fragment, valid_type_name,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum GrammarActionValue {
    Text {
        value: String,
        span: Span,
    },
    FrontendSlot(FrontendSlot),
    FrontendForm(FrontendForm),
    FrontendExpression(FrontendExpression),
    FrontendExpressionList(Vec<FrontendExpression>),
    BinaryTail {
        op: FrontendBinaryOp,
        rhs: FrontendExpression,
        span: Span,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct GrammarActionOutput {
    pub(super) value: GrammarActionValue,
    pub(super) data: SourceData,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct GrammarActionError {
    pub(super) span: Span,
    pub(super) expected: DiagnosticArgValue,
    pub(super) field: Option<Box<str>>,
    pub(super) action: Option<Box<str>>,
    pub(super) arg: Option<Box<str>>,
    pub(super) rule: Option<Box<str>>,
}

impl GrammarActionError {
    fn new(span: impl Into<Span>, expected: DiagnosticArgValue) -> Self {
        Self {
            span: span.into(),
            expected,
            field: None,
            action: None,
            arg: None,
            rule: None,
        }
    }

    fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into().into_boxed_str());
        self
    }

    fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.arg = Some(arg.into().into_boxed_str());
        self
    }

    fn with_action_context(mut self, action: &str, rule: &str) -> Self {
        self.action
            .get_or_insert_with(|| action.to_string().into_boxed_str());
        self.rule
            .get_or_insert_with(|| rule.to_string().into_boxed_str());
        self
    }
}

fn expected_message_arg(id: &'static str, name: &'static str, value: &str) -> DiagnosticArgValue {
    DiagnosticArgValue::Message(DiagnosticMessage::new(id).with_arg(DiagnosticArg::id(name, value)))
}

pub(super) fn evaluate_rule_action(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
) -> Result<Option<GrammarActionOutput>, GrammarActionError> {
    let Some(action) = node.action(rules) else {
        return Ok(None);
    };
    let value = match action.name {
        "emit-class" => {
            evaluate_emit_class(rules, node, action).map(GrammarActionValue::FrontendForm)
        }
        "emit-slot" => evaluate_emit_slot(node, action).map(GrammarActionValue::FrontendSlot),
        "emit-function" => {
            evaluate_emit_function(rules, node, action).map(GrammarActionValue::FrontendForm)
        }
        "emit-integer" => {
            evaluate_emit_integer(node, action).map(GrammarActionValue::FrontendExpression)
        }
        "emit-float" => {
            evaluate_emit_float(node, action).map(GrammarActionValue::FrontendExpression)
        }
        "emit-negate" => action_expression_arg(rules, node, action, "value").map(|value| {
            GrammarActionValue::FrontendExpression(FrontendExpression::Negate {
                value: alloc::boxed::Box::new(value),
                source_span: node.span.into(),
            })
        }),
        "emit-name" => evaluate_emit_name(node, action).map(GrammarActionValue::FrontendExpression),
        "emit-call" => {
            evaluate_emit_call(rules, node, action).map(GrammarActionValue::FrontendExpression)
        }
        "emit-argument-list" => evaluate_emit_argument_list(rules, node, action)
            .map(GrammarActionValue::FrontendExpressionList),
        "emit-argument-tail" => action_expression_arg(rules, node, action, "value")
            .map(|value| GrammarActionValue::FrontendExpressionList(Vec::from([value]))),
        "emit-binary-tail" => (|| {
            let op = action_text_arg(node, action, "op")?;
            let rhs = action_expression_arg(rules, node, action, "rhs")?;
            Ok(GrammarActionValue::BinaryTail {
                op: binary_op_from_text(&op.value).ok_or_else(|| {
                    GrammarActionError::new(
                        op.span,
                        expected_message("grammar.action.binary-operator"),
                    )
                    .with_arg("op")
                })?,
                span: Span::new(op.span.start, expr_span(&rhs).end),
                rhs,
            })
        })(),
        "fold-binary" => {
            evaluate_fold_binary(rules, node, action).map(GrammarActionValue::FrontendExpression)
        }
        _ => Err(GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.known-action", "action", action.name),
        )),
    }
    .map_err(|error| {
        error.with_action_context(action.name, node.name().unwrap_or("<anonymous>"))
    })?;
    Ok(Some(GrammarActionOutput {
        data: grammar_action_output_source_data(action, &value),
        value,
    }))
}

fn evaluate_emit_class(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendForm, GrammarActionError> {
    let name = action_text_arg(node, action, "name")?;
    let class_name = class_name_from_action_text(&name.value).ok_or_else(|| {
        GrammarActionError::new(
            name.span,
            expected_message("grammar.action.valid-class-name"),
        )
        .with_arg("name")
    })?;
    let superclass = action_text_arg(node, action, "superclass")
        .map(|value| value.value)
        .unwrap_or_else(|_| "<object>".to_string());
    let slots = action_list_arg(rules, node, action, "slots")?
        .into_iter()
        .map(|value| match value {
            GrammarActionValue::FrontendSlot(slot) => Ok(slot),
            _ => Err(GrammarActionError::new(
                node.span,
                expected_message("grammar.action.slot-action-output"),
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (index, slot) in slots.iter().enumerate() {
        if slots[..index].iter().any(|prior| prior.name == slot.name) {
            return Err(GrammarActionError::new(
                slot.source_span,
                expected_message("grammar.records.unique-field"),
            )
            .with_field(slot.name.clone()));
        }
    }
    Ok(FrontendForm::class(
        class_name,
        superclass,
        slots,
        node.span.into(),
    ))
}

fn evaluate_emit_slot(
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendSlot, GrammarActionError> {
    let name = action_text_arg(node, action, "name")?;
    let type_name = action_text_arg(node, action, "type")?;
    if !valid_record_field_name(name.value.trim()) {
        return Err(GrammarActionError::new(
            name.span,
            expected_message("grammar.records.valid-field"),
        )
        .with_arg("name")
        .with_field(name.value.clone()));
    }
    if !valid_type_name(type_name.value.trim()) {
        return Err(GrammarActionError::new(
            type_name.span,
            expected_message("grammar.action.field-type-name"),
        )
        .with_arg("type")
        .with_field(name.value.clone()));
    }
    let init_keyword = action_text_arg(node, action, "init-keyword")
        .map(|value| value.value)
        .ok();
    let required = action_bool_arg(action, "required-init-keyword").unwrap_or(false);
    let mut slot = FrontendSlot::new(name.value.trim(), type_name.value.trim(), node.span.into());
    if let Some(init_keyword) = init_keyword {
        slot = slot.with_init_keyword(init_keyword.trim(), required);
    }
    Ok(slot)
}

fn evaluate_emit_function(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendForm, GrammarActionError> {
    let name = action_text_arg(node, action, "name")?;
    if !valid_calculator_function_name(name.value.trim()) {
        return Err(GrammarActionError::new(
            name.span,
            expected_message("grammar.action.calculator-definition"),
        )
        .with_arg("name"));
    }
    let body = action_expression_arg(rules, node, action, "body")?;
    Ok(FrontendForm::function(
        name.value.trim(),
        body,
        node.span.into(),
    ))
}

fn evaluate_emit_integer(
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendExpression, GrammarActionError> {
    let value = action_text_arg(node, action, "value")?;
    Ok(FrontendExpression::Integer {
        value: value.value.parse().map_err(|_| {
            GrammarActionError::new(
                value.span,
                expected_message("grammar.action.integer-literal"),
            )
            .with_arg("value")
        })?,
        source_span: node.span.into(),
    })
}

fn evaluate_emit_float(
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendExpression, GrammarActionError> {
    let value = action_text_arg(node, action, "value")?;
    let parsed = value
        .value
        .parse::<f64>()
        .ok()
        .filter(|parsed| parsed.is_finite())
        .ok_or_else(|| {
            GrammarActionError::new(
                value.span,
                expected_message("grammar.action.finite-float-literal"),
            )
            .with_arg("value")
        })?;
    Ok(FrontendExpression::Float {
        value: interloko_model::FloatBits::from_f64(parsed),
        source_span: node.span.into(),
    })
}

fn evaluate_emit_name(
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendExpression, GrammarActionError> {
    let name = action_text_arg(node, action, "name")?;
    Ok(FrontendExpression::Name {
        name: name.value,
        source_span: node.span.into(),
    })
}

fn evaluate_emit_call(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendExpression, GrammarActionError> {
    let callee = action_text_arg(node, action, "callee")?;
    let args = action_expression_list_arg(rules, node, action, "args").unwrap_or_default();
    Ok(FrontendExpression::Call {
        callee: callee.value,
        args,
        source_span: node.span.into(),
    })
}

fn evaluate_emit_argument_list(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<Vec<FrontendExpression>, GrammarActionError> {
    let mut args = Vec::from([action_expression_arg(rules, node, action, "first")?]);
    args.extend(action_expression_list_arg(rules, node, action, "rest").unwrap_or_default());
    Ok(args)
}

fn evaluate_fold_binary(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
) -> Result<FrontendExpression, GrammarActionError> {
    let mut lhs = action_expression_arg(rules, node, action, "lhs")?;
    for tail in action_binary_tails_arg(rules, node, action, "tails")? {
        let source_span = Span::new(expr_span(&lhs).start, expr_span(&tail.rhs).end);
        lhs = FrontendExpression::Binary {
            op: tail.op,
            lhs: alloc::boxed::Box::new(lhs),
            rhs: alloc::boxed::Box::new(tail.rhs),
            source_span,
        };
    }
    Ok(lhs)
}

fn action_text_arg(
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
    name: &str,
) -> Result<TextValue, GrammarActionError> {
    let Some(arg) = action.args.iter().find(|arg| arg.name == name) else {
        return Err(GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.grammar-argument", "argument", name),
        )
        .with_arg(name));
    };
    if let GrammarActionTerm::Literal(value) = &arg.value {
        return Ok(TextValue {
            value: (*value).to_string(),
            span: node.span.into(),
        });
    }
    let child = captured_child(node, &arg.value, name, "grammar.action.text-argument")?;
    Ok(TextValue {
        value: child.text.trim().to_string(),
        span: child.span.into(),
    })
}

fn captured_child<'a, 's>(
    node: &'a InterpretedRuleNode<'s>,
    term: &GrammarActionTerm<'_>,
    argument: &str,
    expected: &'static str,
) -> Result<&'a InterpretedRuleNode<'s>, GrammarActionError> {
    let (target, child) = match term {
        GrammarActionTerm::Capture { rule } => (
            *rule,
            node.children.iter().find(|child| child.is_rule(rule)),
        ),
        GrammarActionTerm::CaptureByName { name } => (*name, node.find_by_binding(name)),
        _ => {
            return Err(GrammarActionError::new(
                node.span,
                expected_message_arg(expected, "argument", argument),
            )
            .with_arg(argument));
        }
    };
    child.ok_or_else(|| {
        GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.missing-capture", "rule", target),
        )
        .with_arg(argument)
    })
}

fn action_expression_arg(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
    name: &str,
) -> Result<FrontendExpression, GrammarActionError> {
    let value = action_capture_value(rules, node, action, name)?;
    match value {
        GrammarActionValue::FrontendExpression(expression) => Ok(expression),
        _ => Err(GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.expression-argument", "argument", name),
        )
        .with_arg(name)),
    }
}

fn action_expression_list_arg(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
    name: &str,
) -> Result<Vec<FrontendExpression>, GrammarActionError> {
    let values = action_list_arg(rules, node, action, name)?;
    let mut expressions = Vec::new();
    for value in values {
        match value {
            GrammarActionValue::FrontendExpression(expression) => expressions.push(expression),
            GrammarActionValue::FrontendExpressionList(items) => expressions.extend(items),
            _ => {
                return Err(GrammarActionError::new(
                    node.span,
                    expected_message_arg(
                        "grammar.action.expression-list-argument",
                        "argument",
                        name,
                    ),
                )
                .with_arg(name));
            }
        }
    }
    Ok(expressions)
}

fn action_binary_tails_arg(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
    name: &str,
) -> Result<Vec<BinaryTail>, GrammarActionError> {
    action_list_arg(rules, node, action, name)?
        .into_iter()
        .map(|value| match value {
            GrammarActionValue::BinaryTail { op, rhs, span } => Ok(BinaryTail { op, rhs, span }),
            _ => Err(GrammarActionError::new(
                node.span,
                expected_message_arg("grammar.action.binary-tail-argument", "argument", name),
            )
            .with_arg(name)),
        })
        .collect()
}

fn action_capture_value(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
    name: &str,
) -> Result<GrammarActionValue, GrammarActionError> {
    let Some(arg) = action.args.iter().find(|arg| arg.name == name) else {
        return Err(GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.grammar-argument", "argument", name),
        )
        .with_arg(name));
    };
    let child = captured_child(node, &arg.value, name, "grammar.action.capture-argument")?;
    evaluate_node_value(rules, child)
}

fn evaluate_node_value(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
) -> Result<GrammarActionValue, GrammarActionError> {
    if let Some(output) = evaluate_rule_action(rules, node)? {
        return Ok(output.value);
    }
    if let Some(value) =
        node.children
            .iter()
            .find_map(|child| match evaluate_node_value(rules, child) {
                Ok(GrammarActionValue::FrontendExpression(expression)) => {
                    Some(Ok(GrammarActionValue::FrontendExpression(expression)))
                }
                Ok(GrammarActionValue::FrontendExpressionList(items)) => {
                    Some(Ok(GrammarActionValue::FrontendExpressionList(items)))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
    {
        return value;
    }
    Ok(GrammarActionValue::Text {
        value: node.text.trim().to_string(),
        span: node.span.into(),
    })
}

fn action_bool_arg(action: &GrammarAction<'_>, name: &str) -> Option<bool> {
    action
        .args
        .iter()
        .find(|arg| arg.name == name)
        .and_then(|arg| match arg.value {
            GrammarActionTerm::Bool(value) => Some(value),
            _ => None,
        })
}

fn action_list_arg(
    rules: &CompiledGrammar,
    node: &InterpretedRuleNode<'_>,
    action: &GrammarAction<'_>,
    name: &str,
) -> Result<Vec<GrammarActionValue>, GrammarActionError> {
    let Some(arg) = action.args.iter().find(|arg| arg.name == name) else {
        return Err(GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.grammar-argument", "argument", name),
        )
        .with_arg(name));
    };
    let GrammarActionTerm::CaptureAll { rule } = &arg.value else {
        return Err(GrammarActionError::new(
            node.span,
            expected_message_arg("grammar.action.list-argument", "argument", name),
        )
        .with_arg(name));
    };
    node.children
        .iter()
        .filter(|child| child.is_rule(rule))
        .map(|child| {
            evaluate_rule_action(rules, child)?.map_or_else(
                || {
                    Ok(GrammarActionValue::Text {
                        value: child.text.trim().to_string(),
                        span: child.span.into(),
                    })
                },
                |output| Ok(output.value),
            )
        })
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BinaryTail {
    op: FrontendBinaryOp,
    rhs: FrontendExpression,
    span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TextValue {
    value: String,
    span: Span,
}

fn binary_op_from_text(text: &str) -> Option<FrontendBinaryOp> {
    match text.trim() {
        "+" => Some(FrontendBinaryOp::Add),
        "-" => Some(FrontendBinaryOp::Sub),
        "*" => Some(FrontendBinaryOp::Mul),
        "/" => Some(FrontendBinaryOp::Div),
        _ => None,
    }
}

fn expr_span(expression: &FrontendExpression) -> Span {
    match expression {
        FrontendExpression::Integer { source_span, .. }
        | FrontendExpression::Float { source_span, .. }
        | FrontendExpression::Negate { source_span, .. }
        | FrontendExpression::Name { source_span, .. }
        | FrontendExpression::Call { source_span, .. }
        | FrontendExpression::Binary { source_span, .. } => *source_span,
    }
}

fn class_name_from_action_text(text: &str) -> Option<String> {
    let text = text.trim();
    if text.starts_with('<') {
        valid_type_name(text).then(|| text.to_string())
    } else {
        valid_record_type_fragment(text).then(|| format!("<{text}>"))
    }
}

fn grammar_action_output_source_data(
    action: &GrammarAction<'_>,
    value: &GrammarActionValue,
) -> SourceData {
    SourceData::record(
        "grammar-action-output",
        vec![
            source_data::field("action", grammar_action_source_data(action)),
            source_data::field("value", grammar_action_value_source_data(value)),
        ],
    )
}

fn grammar_action_value_source_data(value: &GrammarActionValue) -> SourceData {
    match value {
        GrammarActionValue::Text { value, span } => SourceData::record(
            "action-text",
            vec![
                source_data::field("value", SourceData::string(value.as_str())),
                source_span_data(*span),
            ],
        ),
        GrammarActionValue::FrontendSlot(slot) => frontend_slot_source_data(slot),
        GrammarActionValue::FrontendForm(form) => frontend_form_source_data(form),
        GrammarActionValue::FrontendExpression(expression) => {
            frontend_expression_source_data(expression)
        }
        GrammarActionValue::FrontendExpressionList(items) => {
            SourceData::list(items.iter().map(frontend_expression_source_data).collect())
        }
        GrammarActionValue::BinaryTail { op, rhs, span } => SourceData::record(
            "binary-tail",
            vec![
                source_data::field("op", SourceData::symbol(op.as_str())),
                source_data::field("rhs", frontend_expression_source_data(rhs)),
                source_span_data(*span),
            ],
        ),
    }
}

#[test]
fn composed_actions_use_the_matching_declaration() {
    use arbeto::{interpret_region_compiled, parse_grammar_source_full};
    let grammar = CompiledGrammar::compose(
        parse_grammar_source_full(
            "grammar expressions\nrule atom = value:[0-9] => emit-integer(value: value)",
        ),
        [parse_grammar_source_full(
            "grammar variables\nrule atom += ident:[a-z] => emit-name(name: ident)",
        )],
    )
    .unwrap();
    let evaluate = |text| {
        let tree = interpret_region_compiled(&grammar, "atom", text, 0).unwrap();
        evaluate_rule_action(&grammar, &tree.root)
            .unwrap()
            .unwrap()
            .value
    };
    assert!(matches!(
        evaluate("7"),
        GrammarActionValue::FrontendExpression(FrontendExpression::Integer { value: 7, .. })
    ));
    assert!(
        matches!(evaluate("x"), GrammarActionValue::FrontendExpression(FrontendExpression::Name { name, .. }) if name == "x")
    );
}
