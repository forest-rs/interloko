use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use arbeto::ExpectedFragment;

use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticArgValue, DiagnosticCode};
use crate::identity::SourceFileId;
use crate::syntax::{self, CstElement, CstKind, CstNode, Span, SyntaxTree, Token, TokenKind};

use super::expected_message;
use super::interpreter::{
    CompiledGrammar, InterpretedParseError, InterpretedRuleNode, interpret_rule_error,
};

pub(super) struct BaseLokoParseOutput {
    pub(super) syntax: SyntaxTree,
    pub(super) parse_tree: Option<arbeto::OwnedRuleNode>,
    pub(super) metrics: arbeto::ParseMetrics,
}

pub(super) fn parse_file(
    grammar: &CompiledGrammar,
    source_file: SourceFileId,
    source: &str,
) -> BaseLokoParseOutput {
    let mut report = arbeto::interpret_region_recovering(grammar, "source-file", source, 0);
    if !report.errors.is_empty() {
        recover_bindings(grammar, &mut report);
    }
    // On malformed input ask this grammar once which fragments can start
    // a statement. This includes expression alternatives added by the host
    // as well as the body's let and local forms.
    let starters = if report.errors.is_empty() {
        Vec::new()
    } else {
        interpret_rule_error(grammar, "body-statement", "", 0, 0).expected
    };
    let mut diagnostics = report.errors.into_iter().map(|error| {
        grammar_parse_diagnostic(base_loko_parse_error(grammar, source, error), &starters)
    });
    match report.root {
        Some(root) => {
            let tokens = syntax::lex(source);
            let disagreements = lexer_disagreements(&root, &tokens, source);
            let projector = BaseLokoCstProjector {
                source_file,
                source,
                tokens,
            };
            let parse_tree = root.to_owned_tree();
            let mut syntax = projector.project(&root);
            syntax.diagnostics.extend(disagreements);
            syntax.diagnostics.extend(diagnostics);
            BaseLokoParseOutput {
                parse_tree: Some(parse_tree),
                syntax,
                metrics: report.metrics,
            }
        }
        None => {
            let Some(diagnostic) = diagnostics.next() else {
                // The kernel always returns either a recovered root or
                // at least one fallback parse error. Anything else is
                // a kernel bug, not a recoverable frontend state.
                unreachable!("recovering parse returned neither a root nor an error");
            };
            BaseLokoParseOutput {
                syntax: syntax_tree_with_diagnostic(source_file, source, diagnostic),
                parse_tree: None,
                metrics: report.metrics,
            }
        }
    }
}

// Reparse only rejected definitions. A partial repair must never hide
// the top-level error or replace a valid definition from the strict pass.
fn recover_bindings(grammar: &CompiledGrammar, report: &mut arbeto::RecoveryReport<'static, '_>) {
    let Some(root) = &mut report.root else { return };
    let mut editing = grammar.clone();
    if editing
        .push_layer(arbeto::parse_grammar_source_full(include_str!(
            "../../grammars/recover_loko.grammar"
        )))
        .is_err()
    {
        // A host may replace the body grammar or use these helper names.
        return;
    }
    let mut errors = core::mem::take(&mut report.errors).into_iter();
    for node in &mut root.children {
        if node.kind != arbeto::RuleNodeKind::RecoveryError {
            continue;
        }
        let Some(original) = errors.next() else { break };
        let attempt =
            arbeto::inspect_region_compiled(&editing, "definition", node.text, node.span.start);
        report.metrics.rule_attempts += attempt.metrics.rule_attempts;
        report.metrics.memo_hits += attempt.metrics.memo_hits;
        report.metrics.memo_misses += attempt.metrics.memo_misses;
        report.metrics.memo_probes += attempt.metrics.memo_probes;
        report.metrics.nodes_recorded += attempt.metrics.nodes_recorded;
        if attempt.is_success() {
            let nested = attempt.with_recovery(&editing);
            if !nested.errors.is_empty() {
                *node = nested.root.expect("complete definition");
                report.errors.extend(nested.errors);
                continue;
            }
        }
        report.errors.push(original);
    }
    report.errors.extend(errors);
}

/// Reports every name, type-name word, or number that the lexer split
/// differently from the grammar.
///
/// The grammar decides what source each `name` and `number` node covers, but
/// the CST and AST read that text from lexer tokens. Were the two ever to
/// disagree, the compiler would silently use different text than the grammar
/// matched (historically `x` for the name `x-1`). The lexer shares the
/// grammar's name and number rules, so this should never fire; when it does,
/// it is an internal error that blocks compilation instead of a miscompile.
fn lexer_disagreements(
    root: &InterpretedRuleNode<'_>,
    tokens: &[Token],
    source: &str,
) -> Vec<Diagnostic> {
    root.walk()
        .filter_map(|node| {
            let span = Span::from(node.span);
            let token = token_at(tokens, span.start);
            let lexed = match node.name()? {
                "name" | "type-name-word" => token.and_then(Token::name_span),
                "number" => token
                    .filter(|token| token.kind == TokenKind::Number)
                    .map(|token| token.span),
                _ => return None,
            };
            if lexed == Some(span) {
                return None;
            }
            let lexer_text = lexed
                .or(token.map(|token| token.span))
                .map_or("", |lexed| &source[lexed.start..lexed.end]);
            Some(
                Diagnostic::error(span, DiagnosticCode::SyntaxLexerDisagreement)
                    .with_arg(DiagnosticArg::text(
                        "grammar",
                        &source[span.start..span.end],
                    ))
                    .with_arg(DiagnosticArg::text("lexer", lexer_text)),
            )
        })
        .collect()
}

/// Returns the token that covers byte `offset`, if any.
fn token_at(tokens: &[Token], offset: usize) -> Option<Token> {
    let index = tokens.partition_point(|token| token.span.end <= offset);
    tokens
        .get(index)
        .copied()
        .filter(|token| token.span.start <= offset)
}

fn syntax_tree_with_diagnostic(
    source_file: SourceFileId,
    source: &str,
    diagnostic: Diagnostic,
) -> SyntaxTree {
    SyntaxTree {
        source_file,
        source: source.to_string(),
        tokens: syntax::lex(source),
        root: CstNode::from_children(
            source_file,
            CstKind::Root,
            Vec::new(),
            &[],
            source,
            Span::new(0, source.len()),
        ),
        diagnostics: vec![diagnostic],
    }
}

fn base_loko_parse_error(
    grammar: &super::interpreter::CompiledGrammar,
    source: &str,
    mut error: InterpretedParseError,
) -> InterpretedParseError {
    if error
        .expected
        .iter()
        .any(|expected| matches!(expected, ExpectedFragment::EndOfRegion))
    {
        error = interpret_rule_error(grammar, "definition", source, error.span.start, 0);
    }
    error
}

/// Reports a parse failure at the fragment where the source stopped
/// matching, naming what could have come there in a reader's terms.
///
/// The grammar lists every fragment it tried at the failure: each operator
/// that could have continued the expression before it, each token that
/// could have started an expression, and the rules that failed there. The
/// operators are left out, since one is always possible after an operand,
/// and an expression's starting tokens and rules collapse into
/// "expression", reported as `syntax.expected-expression` when nothing
/// else could have come there.
fn grammar_parse_diagnostic(
    error: InterpretedParseError,
    starters: &[ExpectedFragment<'_>],
) -> Diagnostic {
    let expression = error.expected.iter().any(
        |fragment| matches!(fragment, ExpectedFragment::Rule(rule) if is_expression_rule(rule)),
    );
    let mut type_expected = false;
    let mut name_expected = false;
    let mut alternatives: Vec<DiagnosticArgValue> = Vec::new();
    for fragment in &error.expected {
        match fragment {
            ExpectedFragment::Rule(
                "type-annotation-value" | "nominal-type" | "annotation-type" | "type-name",
            ) => type_expected = true,
            ExpectedFragment::Rule("name") => name_expected = true,
            ExpectedFragment::Literal(text)
                if !(expression && starters.contains(fragment)) && !continues_operand(text) =>
            {
                let value = DiagnosticArgValue::Text(alloc::format!("`{text}`"));
                if !alternatives.contains(&value) {
                    alternatives.push(value);
                }
            }
            _ => {}
        }
    }
    if type_expected && !expression {
        alternatives.retain(|value| {
            !matches!(
                value,
                DiagnosticArgValue::Text(text)
                    if matches!(text.as_str(), "`callable`" | "`limited`" | "`class`" | "`<`")
            )
        });
        alternatives.insert(0, expected_message("grammar.expected-type"));
    }
    if name_expected && !expression {
        alternatives.insert(0, expected_message("grammar.expected-name"));
    }
    if expression {
        if alternatives.is_empty() {
            return Diagnostic::error(error.span.into(), DiagnosticCode::SyntaxExpectedExpression)
                .with_arg(DiagnosticArg::new(
                    "expected",
                    expected_message("grammar.expected-expression"),
                ));
        }
        alternatives.insert(0, expected_message("grammar.expected-expression"));
    }
    let expected = if !alternatives.is_empty() {
        DiagnosticArgValue::Alternatives(alternatives)
    } else {
        expected_message("grammar.expected-base-loko")
    };
    Diagnostic::error(error.span.into(), DiagnosticCode::SyntaxExpectedToken)
        .with_arg(DiagnosticArg::new("expected", expected))
}

/// Whether `text` is an operator or accessor that continues the operand
/// before it, such as `+`, `.` or `:=`.
fn continues_operand(text: &str) -> bool {
    match syntax::lex(text).as_slice() {
        [token] => {
            token.kind.is_infix_operator()
                || matches!(
                    token.kind,
                    TokenKind::Dot | TokenKind::LBracket | TokenKind::Assign
                )
        }
        _ => false,
    }
}

/// Whether `rule` matches an expression, or a part of one standing for it.
fn is_expression_rule(rule: &str) -> bool {
    matches!(
        rule,
        "expression"
            | "handle-expression"
            | "block-expression"
            | "begin-expression"
            | "while-expression"
            | "until-expression"
            | "for-expression"
            | "if-expression"
            | "unless-expression"
            | "case-expression"
            | "select-expression"
            | "assignment-expression"
            | "assignment-target"
            | "logical-expression"
            | "comparison-expression"
            | "additive-expression"
            | "multiplicative-expression"
            | "power-expression"
            | "unary-expression"
            | "negative-expression"
            | "not-expression"
            | "postfix-expression"
            | "primary-expression"
            | "statement"
            | "method-expression"
            | "parenthesized-expression"
            | "vector-expression"
            | "list-expression"
            | "call-expression"
            | "name-expression"
            | "operator-name"
            | "type-expression"
            | "number-literal"
            | "bool-literal"
            | "string-literal"
            | "character-literal"
            | "symbol-literal"
            | "keyword-symbol"
    )
}

struct BaseLokoCstProjector<'source> {
    source_file: SourceFileId,
    source: &'source str,
    tokens: Vec<Token>,
}

impl BaseLokoCstProjector<'_> {
    fn project(self, root: &InterpretedRuleNode<'_>) -> SyntaxTree {
        let root = self.build_root(root);
        SyntaxTree {
            source_file: self.source_file,
            source: self.source.to_string(),
            tokens: self.tokens,
            root,
            diagnostics: Vec::new(),
        }
    }

    fn build_root(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let children = node
            .children
            .iter()
            .filter(|child| child.is_rule("definition"))
            .filter_map(|definition| self.build_definition(definition))
            .map(CstElement::Node)
            .collect();
        self.node(CstKind::Root, children, node.span)
    }

    fn build_definition(&self, node: &InterpretedRuleNode<'_>) -> Option<CstNode> {
        node.children
            .iter()
            .find_map(|child| match child.name().unwrap_or("") {
                "class-definition" => Some(self.build_class(child)),
                "generic-definition" => Some(self.build_generic(child)),
                "method-definition" => Some(self.build_callable(child, CstKind::Method)),
                "function-definition" => Some(self.build_callable(child, CstKind::Function)),
                "constant-definition" => Some(self.build_constant(child)),
                _ => None,
            })
    }

    fn build_constant(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let value = node
            .children
            .iter()
            .find(|child| child.is_rule("expression"))
            .map(|expr| self.build_expr(expr));
        let mut roles = Vec::new();
        self.collect_child_roles(
            node,
            "value-definition-name",
            CstKind::ValueDefinitionName,
            &mut roles,
        );
        self.collect_type_roles_from_rule_children(node, &["type-annotation"], &mut roles);
        let excluded = value
            .as_ref()
            .map_or_else(Vec::new, |value| vec![value.span]);
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        if let Some(value) = value {
            children.push(CstElement::Node(value));
        }
        self.node(CstKind::Constant, self.sorted(children), node.span)
    }

    fn build_class(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut roles = Vec::new();
        self.collect_child_roles(
            node,
            "type-definition-name",
            CstKind::TypeDefinitionName,
            &mut roles,
        );
        for superclass in node
            .children
            .iter()
            .filter(|child| child.is_rule("superclass"))
        {
            self.collect_child_roles(
                superclass,
                "superclass-type",
                CstKind::SuperclassType,
                &mut roles,
            );
        }
        let slots = node
            .children
            .iter()
            .filter(|child| child.is_rule("slot-declaration"))
            .map(|slot| self.build_slot(slot))
            .collect::<Vec<_>>();
        let excluded = slots.iter().map(|slot| slot.span).collect::<Vec<_>>();
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        children.extend(slots.into_iter().map(CstElement::Node));
        self.node(CstKind::Class, self.sorted(children), node.span)
    }

    fn build_slot(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let inner = node
            .children
            .iter()
            .find(|child| {
                matches!(
                    child.name().unwrap_or(""),
                    "constant-slot-declaration" | "mutable-slot-declaration"
                )
            })
            .unwrap_or(node);
        let options = inner
            .children
            .iter()
            .filter(|child| child.is_rule("slot-option-tail"))
            .filter_map(|tail| {
                tail.children
                    .iter()
                    .find(|child| child.is_rule("slot-option"))
            })
            .map(|option| self.build_slot_option(option))
            .collect::<Vec<_>>();
        // `slot x = expr`: the expression is a child of the slot itself,
        // after its `=` token.
        let init = inner
            .children
            .iter()
            .filter(|child| child.is_rule("slot-init"))
            .filter_map(|init| {
                init.children
                    .iter()
                    .find(|child| child.is_rule("expression"))
            })
            .map(|expr| self.build_expr(expr))
            .collect::<Vec<_>>();
        let mut roles = Vec::new();
        self.collect_child_roles(inner, "slot-name", CstKind::SlotName, &mut roles);
        self.collect_type_roles_from_rule_children(inner, &["type-annotation"], &mut roles);
        let excluded = options
            .iter()
            .chain(&init)
            .map(|node| node.span)
            .collect::<Vec<_>>();
        let mut children = self.direct_tokens(inner.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        children.extend(init.into_iter().map(CstElement::Node));
        children.extend(options.into_iter().map(CstElement::Node));
        self.node(CstKind::SlotDecl, self.sorted(children), inner.span)
    }

    fn build_slot_option(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let inner = node
            .children
            .iter()
            .find(|child| {
                matches!(
                    child.name().unwrap_or(""),
                    "init-value-option"
                        | "init-function-option"
                        | "init-keyword-option"
                        | "required-init-keyword-option"
                        | "extension-slot-option"
                )
            })
            .unwrap_or(node);
        let expr = inner
            .children
            .iter()
            .find(|child| child.is_rule("expression"))
            .map(|expr| self.build_expr(expr));
        let slot_keyword = inner
            .children
            .iter()
            .find(|child| child.is_rule("slot-keyword"))
            .map(|keyword| self.leaf(CstKind::SlotKeyword, keyword));
        let mut excluded = Vec::new();
        if let Some(expr) = &expr {
            excluded.push(expr.span);
        }
        if let Some(slot_keyword) = &slot_keyword {
            excluded.push(slot_keyword.span);
        }
        let mut children = self.direct_tokens(inner.span, &excluded);
        if let Some(slot_keyword) = slot_keyword {
            children.push(CstElement::Node(slot_keyword));
        }
        if let Some(expr) = expr {
            children.push(CstElement::Node(expr));
        }
        self.node(CstKind::SlotOption, self.sorted(children), inner.span)
    }

    fn build_generic(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let params = node
            .children
            .iter()
            .find(|child| child.is_rule("parameter-list"))
            .map(|params| self.build_parameter_list(params));
        let mut roles = Vec::new();
        self.collect_child_roles(
            node,
            "value-definition-name",
            CstKind::ValueDefinitionName,
            &mut roles,
        );
        self.collect_type_roles_from_rule_children(node, &["result-annotation"], &mut roles);
        let excluded = params
            .as_ref()
            .map_or_else(Vec::new, |params| vec![params.span]);
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        if let Some(params) = params {
            children.push(CstElement::Node(params));
        }
        self.node(CstKind::Generic, self.sorted(children), node.span)
    }

    fn build_callable(&self, node: &InterpretedRuleNode<'_>, kind: CstKind) -> CstNode {
        let params = node
            .children
            .iter()
            .find(|child| child.is_rule("parameter-list"))
            .map(|params| self.build_parameter_list(params));
        let body = node
            .children
            .iter()
            .find(|child| child.is_rule("body"))
            .map(|body| self.build_body(body));
        let mut roles = Vec::new();
        self.collect_child_roles(
            node,
            "value-definition-name",
            CstKind::ValueDefinitionName,
            &mut roles,
        );
        self.collect_type_roles_from_rule_children(node, &["result-annotation"], &mut roles);
        let mut excluded = Vec::new();
        if let Some(params) = &params {
            excluded.push(params.span);
        }
        if let Some(body) = &body {
            excluded.push(body.span);
        }
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        if let Some(params) = params {
            children.push(CstElement::Node(params));
        }
        if let Some(body) = body {
            children.push(CstElement::Node(body));
        }
        self.node(kind, self.sorted(children), node.span)
    }

    fn build_parameter_list(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut roles = Vec::new();
        let mut nested = Vec::new();
        self.collect_parameters(&node.children, &mut roles, &mut nested);
        let excluded = nested.iter().map(|nested| nested.span).collect::<Vec<_>>();
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        children.extend(nested.into_iter().map(CstElement::Node));
        self.node(CstKind::ParameterList, self.sorted(children), node.span)
    }

    /// Collects a parameter list's required parameters as name and type
    /// roles, and its `#rest` and `#key` parameters as nodes of their own.
    fn collect_parameters(
        &self,
        children: &[InterpretedRuleNode<'_>],
        roles: &mut Vec<CstNode>,
        nested: &mut Vec<CstNode>,
    ) {
        for child in children {
            if child.is_rule("parameter-tail") {
                self.collect_parameters(&child.children, roles, nested);
            } else if child.is_rule("keyword-parameters") {
                nested.extend(
                    child
                        .children
                        .iter()
                        .filter(|keyword| keyword.is_rule("keyword-parameter"))
                        .map(|keyword| self.build_keyword_parameter(keyword)),
                );
            } else if child.is_rule("rest-parameter") {
                let mut rest_roles = Vec::new();
                self.collect_role_nodes(
                    child,
                    "parameter-name",
                    CstKind::ParameterName,
                    &mut rest_roles,
                );
                self.collect_annotation_type_roles(child, &mut rest_roles);
                nested.push(self.node_with_nested_and_roles(
                    CstKind::RestParameter,
                    child,
                    Vec::new(),
                    rest_roles,
                ));
            } else {
                self.collect_role_nodes(child, "parameter-name", CstKind::ParameterName, roles);
                self.collect_annotation_type_roles(child, roles);
            }
        }
    }

    /// Builds `name :: <type> = default` after `#key`: the name and type
    /// roles, then the default expression.
    fn build_keyword_parameter(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut roles = Vec::new();
        self.collect_child_roles(
            node,
            "keyword-parameter-name",
            CstKind::KeywordParameterName,
            &mut roles,
        );
        self.collect_type_roles_from_rule_children(node, &["type-annotation"], &mut roles);
        let default = node
            .children
            .iter()
            .filter(|child| child.is_rule("keyword-default"))
            .filter_map(|child| {
                child
                    .children
                    .iter()
                    .find(|expr| expr.is_rule("expression"))
            })
            .map(|expr| self.build_expr(expr))
            .collect();
        self.node_with_nested_and_roles(CstKind::KeywordParameter, node, default, roles)
    }

    fn build_body(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let statements = node
            .children
            .iter()
            .filter(|child| child.is_rule("body-statement"))
            .filter_map(|statement| statement.children.first())
            .map(|statement| {
                if statement.is_rule("let-statement") {
                    self.build_let(statement)
                } else if statement.is_rule("local-statement") {
                    self.build_local(statement)
                } else {
                    self.build_expression_statement(statement)
                }
            })
            .collect::<Vec<_>>();
        let expr = node
            .children
            .iter()
            .find(|child| {
                child.is_rule("expression")
                    && (!child.span.is_empty() || !child.children.is_empty())
            })
            .map(|expr| self.build_expr(expr));
        let mut children = statements
            .into_iter()
            .map(CstElement::Node)
            .collect::<Vec<_>>();
        if let Some(expr) = expr {
            children.push(CstElement::Node(expr));
        }
        self.node(CstKind::Body, self.sorted(children), node.span)
    }

    /// Builds `local method … end, method … end;`: one node per method,
    /// each built as a defined method's is.
    fn build_local(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut methods = Vec::new();
        self.collect_local_methods(node, &mut methods);
        self.node_with_nested(CstKind::LocalStmt, node, methods)
    }

    fn collect_local_methods(&self, node: &InterpretedRuleNode<'_>, out: &mut Vec<CstNode>) {
        for child in &node.children {
            if child.is_rule("local-method") {
                out.push(self.build_callable(child, CstKind::LocalMethod));
            } else if !child.is_rule("body") {
                self.collect_local_methods(child, out);
            }
        }
    }

    /// Builds `expression ;`, an expression a body evaluates for effect.
    fn build_expression_statement(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let expr = node
            .children
            .iter()
            .find(|child| child.is_rule("expression"))
            .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr));
        let mut children = self.direct_tokens(node.span, &[expr.span]);
        children.push(CstElement::Node(expr));
        self.node(CstKind::ExprStmt, self.sorted(children), node.span)
    }

    fn build_let(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let expr = node
            .children
            .iter()
            .find(|child| child.is_rule("expression"))
            .map(|expr| self.build_expr(expr));
        let mut roles = Vec::new();
        if let Some(binding) = node
            .children
            .iter()
            .find(|child| child.is_rule("let-binding"))
        {
            self.collect_role_nodes(binding, "let-name", CstKind::LetName, &mut roles);
            self.collect_annotation_type_roles(binding, &mut roles);
        }
        let excluded = expr.as_ref().map_or_else(Vec::new, |expr| vec![expr.span]);
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        if let Some(expr) = expr {
            children.push(CstElement::Node(expr));
        }
        self.node(CstKind::LetStmt, self.sorted(children), node.span)
    }

    fn build_expr(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        match node.name().unwrap_or("") {
            "expression" => self.unwrap_first_expr(node),
            "handle-expression" => self.build_handle(node),
            "block-expression" => self.build_block(node),
            "begin-expression" => {
                let body = self.bodies(node);
                self.node_with_nested(CstKind::BeginExpr, node, body)
            }
            "restart-clause" => self.build_restart(node),
            "while-expression" => self.build_loop(node, CstKind::WhileExpr),
            "until-expression" => self.build_loop(node, CstKind::UntilExpr),
            "for-expression" => self.build_for(node),
            "if-expression" => self.build_if(node),
            "unless-expression" => self.build_unless(node),
            "case-expression" => self.build_case(node),
            "select-expression" => self.build_select(node),
            "assignment-expression" => self.build_assignment(node),
            "assignment-target" => self.unwrap_first_expr(node),
            "logical-expression" => self.build_logical(node),
            "comparison-expression" => self.build_comparison(node),
            "additive-expression" => self.build_additive(node),
            "multiplicative-expression" => self.build_multiplicative(node),
            "power-expression" => self.build_power(node),
            "unary-expression" => self.unwrap_first_expr(node),
            "negative-expression" => self.build_unary(node, TokenKind::Minus),
            "not-expression" => self.build_unary(node, TokenKind::Tilde),
            "postfix-expression" => self.build_postfix(node),
            "primary-expression" | "statement" => self.unwrap_first_expr(node),
            "parenthesized-expression" => node
                .children
                .iter()
                .find(|child| child.is_rule("expression"))
                .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr)),
            "method-expression" => self.build_callable(node, CstKind::MethodExpr),
            "vector-expression" => self.build_vector(node),
            "list-expression" => self.build_list(node),
            "call-expression" => self.build_call(node),
            "argument-list" => self.build_argument_list(node),
            "keyword-argument" => self.build_keyword_arg(node),
            "name-expression" | "operator-name" => self.leaf(CstKind::NameExpr, node),
            "type-expression" => self.build_type_expr(node),
            "number-literal" => self.leaf(CstKind::NumberExpr, node),
            "bool-literal" => self.leaf(CstKind::BoolExpr, node),
            "string-literal" => self.leaf(CstKind::StringExpr, node),
            "character-literal" => self.leaf(CstKind::CharacterExpr, node),
            "symbol-literal" => self.leaf(CstKind::SymbolExpr, node),
            "keyword-symbol" => self.build_keyword_symbol(node),
            _ => self.unwrap_first_expr(node),
        }
    }

    fn unwrap_first_expr(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        node.children
            .iter()
            .find(|child| child.name().is_some_and(|name| self.is_expr_rule(name)))
            .map_or_else(
                || self.error_node(node.span),
                |child| self.build_expr(child),
            )
    }

    fn build_keyword_symbol(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        self.leaf(CstKind::KeywordExpr, node)
    }

    fn build_type_expr(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut roles = Vec::new();
        self.collect_child_roles(
            node,
            "expression-type-name",
            CstKind::ExpressionTypeName,
            &mut roles,
        );
        let mut children = self.direct_tokens(node.span, &[]);
        children.extend(roles.into_iter().map(CstElement::Node));
        self.node(CstKind::TypeExpr, self.sorted(children), node.span)
    }

    /// Builds `handle body with restart-clause end`: the body, then the
    /// restart clause.
    fn build_handle(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let nested = node
            .children
            .iter()
            .filter_map(|child| {
                if child.is_rule("body") {
                    Some(self.build_body(child))
                } else if child.is_rule("restart-clause") {
                    Some(self.build_restart(child))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        self.node_with_nested(CstKind::HandleExpr, node, nested)
    }

    fn build_block(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = Vec::new();
        for child in &node.children {
            if child.is_rule("body") {
                nested.push(self.build_body(child));
            } else if child.is_rule("cleanup-clause") {
                let body = child
                    .children
                    .iter()
                    .find(|body| body.is_rule("body"))
                    .map(|body| vec![self.build_body(body)])
                    .unwrap_or_default();
                nested.push(self.node_with_nested(CstKind::CleanupClause, child, body));
            } else if child.is_rule("exception-clause") {
                // An exception clause is a restart clause in Dylan's
                // spelling: its condition, then its body.
                nested.push(self.build_restart(child));
            }
        }
        // Only this block's own exit name: a block nested in the body
        // binds its own.
        let mut roles = Vec::new();
        self.collect_child_roles(node, "block-exit-name", CstKind::BlockExitName, &mut roles);
        self.node_with_nested_and_roles(CstKind::BlockExpr, node, nested, roles)
    }

    /// Builds a restart clause, `restart condition guard? body`, or a
    /// block's `exception (condition) body`: the body, the guard, and the
    /// condition's name and type roles.
    fn build_restart(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = node
            .children
            .iter()
            .find(|child| child.is_rule("body"))
            .map(|body| vec![self.build_body(body)])
            .unwrap_or_default();
        if let Some(guard) = node
            .children
            .iter()
            .find(|child| child.is_rule("restart-guard"))
        {
            let test = guard
                .children
                .iter()
                .find(|child| child.is_rule("expression"))
                .map(|expr| vec![self.build_expr(expr)])
                .unwrap_or_default();
            nested.push(self.node_with_nested(CstKind::RestartGuard, guard, test));
        }
        let mut roles = Vec::new();
        if let Some(condition) = node
            .children
            .iter()
            .find(|child| child.is_rule("restart-condition"))
        {
            self.collect_role_nodes(condition, "restart-name", CstKind::RestartName, &mut roles);
            self.collect_role_nodes(
                condition,
                "restart-condition-type",
                CstKind::RestartConditionType,
                &mut roles,
            );
            self.collect_annotation_type_roles(condition, &mut roles);
        }
        self.node_with_nested_and_roles(CstKind::RestartClause, node, nested, roles)
    }

    /// Builds `while (test) body end` or `until (test) body end`: the test
    /// expression, then the body.
    fn build_loop(&self, node: &InterpretedRuleNode<'_>, kind: CstKind) -> CstNode {
        let nested = node
            .children
            .iter()
            .filter_map(|child| {
                if child.is_rule("expression") {
                    Some(self.build_expr(child))
                } else if child.is_rule("body") {
                    Some(self.build_body(child))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        self.node_with_nested(kind, node, nested)
    }

    /// Builds `for (clause, ...) body end`: each clause in order, then the
    /// body.
    fn build_for(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = Vec::new();
        self.collect_for_clauses(node, &mut nested);
        nested.extend(
            node.children
                .iter()
                .filter(|child| child.is_rule("body"))
                .map(|body| self.build_body(body)),
        );
        self.node_with_nested(CstKind::ForExpr, node, nested)
    }

    /// Collects the clauses of a `for`, which the clause list nests, without
    /// entering the body or a clause's own expressions.
    fn collect_for_clauses(&self, node: &InterpretedRuleNode<'_>, out: &mut Vec<CstNode>) {
        for child in &node.children {
            if child.is_rule("numeric-for-clause") {
                out.push(self.build_numeric_for_clause(child));
            } else if child.is_rule("collection-for-clause") {
                out.push(self.build_collection_for_clause(child));
            } else if !child.is_rule("body") && !child.is_rule("expression") {
                self.collect_for_clauses(child, out);
            }
        }
    }

    /// Builds `name in collection`: the variable's name and type roles, then
    /// the collection expression.
    fn build_collection_for_clause(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let nested = node
            .children
            .iter()
            .filter(|child| child.is_rule("expression"))
            .map(|expr| self.build_expr(expr))
            .collect::<Vec<_>>();
        let mut roles = Vec::new();
        if let Some(binding) = node
            .children
            .iter()
            .find(|child| child.is_rule("let-name-binding"))
        {
            self.collect_role_nodes(binding, "let-name", CstKind::LetName, &mut roles);
            self.collect_annotation_type_roles(binding, &mut roles);
        }
        self.node_with_nested_and_roles(CstKind::CollectionForClause, node, nested, roles)
    }

    /// Builds `name from start (to|below|above bound)? (by step)?`: the
    /// variable's name and type roles, and each expression after the word
    /// that introduces it, which stays a direct token.
    fn build_numeric_for_clause(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = Vec::new();
        for child in &node.children {
            if child.is_rule("expression") {
                nested.push(self.build_expr(child));
            } else if child.is_rule("for-bound") || child.is_rule("for-step") {
                nested.extend(
                    child
                        .children
                        .iter()
                        .filter(|part| part.is_rule("expression"))
                        .map(|expr| self.build_expr(expr)),
                );
            }
        }
        let mut roles = Vec::new();
        if let Some(binding) = node
            .children
            .iter()
            .find(|child| child.is_rule("let-name-binding"))
        {
            self.collect_role_nodes(binding, "let-name", CstKind::LetName, &mut roles);
            self.collect_annotation_type_roles(binding, &mut roles);
        }
        self.node_with_nested_and_roles(CstKind::NumericForClause, node, nested, roles)
    }

    /// Builds `if (test) body elseif-clause* else-clause? end`: the test and
    /// body, then one [`CstKind::ElseifClause`] per `elseif` and an
    /// [`CstKind::ElseClause`] for the `else`.
    fn build_if(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = self.test_and_body(node);
        for child in &node.children {
            if child.is_rule("elseif-clause") {
                let clause = self.test_and_body(child);
                nested.push(self.node_with_nested(CstKind::ElseifClause, child, clause));
            } else if child.is_rule("else-clause") {
                let body = self.bodies(child);
                nested.push(self.node_with_nested(CstKind::ElseClause, child, body));
            }
        }
        self.node_with_nested(CstKind::IfExpr, node, nested)
    }

    fn build_unless(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let nested = self.test_and_body(node);
        self.node_with_nested(CstKind::UnlessExpr, node, nested)
    }

    /// Builds `case clause* otherwise-clause? end`, one
    /// [`CstKind::CaseClause`] per `test => body` and an
    /// [`CstKind::OtherwiseClause`] for the `otherwise`.
    fn build_case(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = Vec::new();
        for child in &node.children {
            if child.is_rule("case-clause") {
                let clause = self.test_and_body(child);
                nested.push(self.node_with_nested(CstKind::CaseClause, child, clause));
            } else if child.is_rule("otherwise-clause") {
                let body = self.bodies(child);
                nested.push(self.node_with_nested(CstKind::OtherwiseClause, child, body));
            }
        }
        self.node_with_nested(CstKind::CaseExpr, node, nested)
    }

    /// Builds `select (target select-test?) select-clause* otherwise-clause?
    /// end`: the target, a [`CstKind::SelectTest`] for `by test`, one
    /// [`CstKind::SelectClause`] per `key, key => body`, and an
    /// [`CstKind::OtherwiseClause`] for the `otherwise`.
    fn build_select(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = Vec::new();
        for child in &node.children {
            if child.is_rule("expression") {
                nested.push(self.build_expr(child));
            } else if child.is_rule("select-test") {
                let test = self.test_and_body(child);
                nested.push(self.node_with_nested(CstKind::SelectTest, child, test));
            } else if child.is_rule("select-clause") {
                let clause = self.test_and_body(child);
                nested.push(self.node_with_nested(CstKind::SelectClause, child, clause));
            } else if child.is_rule("otherwise-clause") {
                let body = self.bodies(child);
                nested.push(self.node_with_nested(CstKind::OtherwiseClause, child, body));
            }
        }
        self.node_with_nested(CstKind::SelectExpr, node, nested)
    }

    /// The test expression and the body directly under a conditional rule
    /// or clause, in source order.
    fn test_and_body(&self, node: &InterpretedRuleNode<'_>) -> Vec<CstNode> {
        node.children
            .iter()
            .filter_map(|child| {
                if child.is_rule("expression") {
                    Some(self.build_expr(child))
                } else if child.is_rule("body") {
                    Some(self.build_body(child))
                } else {
                    None
                }
            })
            .collect()
    }

    fn bodies(&self, node: &InterpretedRuleNode<'_>) -> Vec<CstNode> {
        node.children
            .iter()
            .filter(|child| child.is_rule("body"))
            .map(|body| self.build_body(body))
            .collect()
    }

    fn build_assignment(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        if let Some(target_rule) = node
            .children
            .iter()
            .find(|child| child.is_rule("assignment-target"))
        {
            let target = self.build_expr(target_rule);
            let value = node
                .children
                .iter()
                .find(|child| child.is_rule("expression"))
                .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr));
            let children = vec![
                CstElement::Node(target),
                CstElement::Token(self.first_token_index(node.span, TokenKind::Assign)),
                CstElement::Node(value),
            ];
            return self.node(CstKind::SlotAssignExpr, children, node.span);
        }

        let target = node
            .children
            .iter()
            .find(|child| child.is_rule("logical-expression"))
            .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr));
        let Some(tail) = node
            .children
            .iter()
            .find(|child| child.is_rule("assignment-tail"))
        else {
            return target;
        };
        let value = tail
            .children
            .iter()
            .find(|child| child.is_rule("expression"))
            .map_or_else(|| self.error_node(tail.span), |expr| self.build_expr(expr));
        let children = vec![
            CstElement::Node(target),
            CstElement::Token(self.first_token_index(tail.span, TokenKind::Assign)),
            CstElement::Node(value),
        ];
        self.node(CstKind::SlotAssignExpr, children, node.span)
    }

    /// Folds `a & b | c` left to right into binary expressions: `&` and `|`
    /// share one precedence, below the comparisons, as in Dylan.
    fn build_logical(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let operands = node
            .children
            .iter()
            .filter(|child| child.is_rule("comparison-expression"))
            .collect::<Vec<_>>();
        let Some(first) = operands.first() else {
            return self.error_node(node.span);
        };
        let mut folded = self.build_expr(first);
        for rhs_node in operands.into_iter().skip(1) {
            let rhs = self.build_expr(rhs_node);
            let op = self.first_operator_token(Span::new(folded.span.end, rhs.span.start));
            let span = folded.span.cover(rhs.span);
            folded = self.node(
                CstKind::BinaryExpr,
                vec![
                    CstElement::Node(folded),
                    CstElement::Token(op),
                    CstElement::Node(rhs),
                ],
                span,
            );
        }
        folded
    }

    fn build_comparison(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let lhs = node
            .children
            .iter()
            .find(|child| child.is_rule("additive-expression"))
            .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr));
        let Some(tail) = node
            .children
            .iter()
            .find(|child| child.is_rule("comparison-tail"))
        else {
            return lhs;
        };
        let rhs = tail
            .children
            .iter()
            .find(|child| child.is_rule("additive-expression"))
            .map_or_else(|| self.error_node(tail.span), |expr| self.build_expr(expr));
        let op = self.first_operator_token(tail.span);
        self.node(
            CstKind::BinaryExpr,
            vec![
                CstElement::Node(lhs),
                CstElement::Token(op),
                CstElement::Node(rhs),
            ],
            node.span,
        )
    }

    fn build_additive(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let operands = node
            .children
            .iter()
            .filter(|child| child.is_rule("multiplicative-expression"))
            .collect::<Vec<_>>();
        let Some(first) = operands.first() else {
            return self.error_node(node.span);
        };
        if operands.len() == 1 {
            return self.build_expr(first);
        }
        let mut folded = self.build_expr(first);
        for rhs_node in operands.into_iter().skip(1) {
            let rhs = self.build_expr(rhs_node);
            let op = self.first_operator_token(Span::new(folded.span.end, rhs.span.start));
            let span = folded.span.cover(rhs.span);
            folded = self.node(
                CstKind::BinaryExpr,
                vec![
                    CstElement::Node(folded),
                    CstElement::Token(op),
                    CstElement::Node(rhs),
                ],
                span,
            );
        }
        folded
    }

    fn build_multiplicative(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let operands = node
            .children
            .iter()
            .filter(|child| child.is_rule("power-expression"))
            .collect::<Vec<_>>();
        let Some(first) = operands.first() else {
            return self.error_node(node.span);
        };
        if operands.len() == 1 {
            return self.build_expr(first);
        }
        let mut folded = self.build_expr(first);
        for rhs_node in operands.into_iter().skip(1) {
            let rhs = self.build_expr(rhs_node);
            let op = self.first_operator_token(Span::new(folded.span.end, rhs.span.start));
            let span = folded.span.cover(rhs.span);
            folded = self.node(
                CstKind::BinaryExpr,
                vec![
                    CstElement::Node(folded),
                    CstElement::Token(op),
                    CstElement::Node(rhs),
                ],
                span,
            );
        }
        folded
    }

    /// Builds `base ^ exponent`, whose exponent is itself a power, so `^`
    /// associates to the right.
    fn build_power(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let base = node
            .children
            .iter()
            .find(|child| child.is_rule("unary-expression"))
            .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr));
        let Some(exponent) = node
            .children
            .iter()
            .find(|child| child.is_rule("power-expression"))
        else {
            return base;
        };
        let exponent = self.build_expr(exponent);
        let op = self.first_token_index(
            Span::new(base.span.end, exponent.span.start),
            TokenKind::Caret,
        );
        self.node(
            CstKind::BinaryExpr,
            vec![
                CstElement::Node(base),
                CstElement::Token(op),
                CstElement::Node(exponent),
            ],
            node.span,
        )
    }

    /// Builds a prefix `-` or `~` applied to a unary expression.
    fn build_unary(&self, node: &InterpretedRuleNode<'_>, operator: TokenKind) -> CstNode {
        let expr = node
            .children
            .iter()
            .find(|child| child.is_rule("unary-expression"))
            .map_or_else(|| self.error_node(node.span), |expr| self.build_expr(expr));
        self.node(
            CstKind::UnaryExpr,
            vec![
                CstElement::Token(self.first_token_index(node.span, operator)),
                CstElement::Node(expr),
            ],
            node.span,
        )
    }

    fn build_postfix(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let Some(primary) = node
            .children
            .iter()
            .find(|child| child.is_rule("primary-expression"))
        else {
            return self.error_node(node.span);
        };
        let mut folded = self.build_expr(primary);
        // Accesses fold left in source order: `a.b[i].c` reads `b` of `a`,
        // indexes it, then reads `c` of the element.
        for access in &node.children {
            if access.is_rule("index-access") {
                let Some(key) = access
                    .children
                    .iter()
                    .find(|child| child.is_rule("expression"))
                else {
                    return self.error_node(node.span);
                };
                let key = self.build_expr(key);
                let open = self.first_token_index(
                    Span::new(folded.span.end, key.span.start),
                    TokenKind::LBracket,
                );
                let close = self.first_token_index(
                    Span::new(key.span.end, Span::from(access.span).end),
                    TokenKind::RBracket,
                );
                let span = folded.span.cover(self.tokens[close].span);
                folded = self.node(
                    CstKind::IndexExpr,
                    vec![
                        CstElement::Node(folded),
                        CstElement::Token(open),
                        CstElement::Node(key),
                        CstElement::Token(close),
                    ],
                    span,
                );
                continue;
            }
            if access.is_rule("call-arguments") {
                // `f(1)(2)` calls the value `f(1)` answers.
                let start = folded.span.start;
                let mut children = vec![CstElement::Node(folded)];
                let arg_list = access
                    .children
                    .iter()
                    .find(|child| child.is_rule("argument-list"))
                    .map(|args| self.build_argument_list(args));
                let excluded = arg_list
                    .as_ref()
                    .map_or_else(Vec::new, |args| vec![args.span]);
                children.extend(self.direct_tokens(access.span, &excluded));
                if let Some(arg_list) = arg_list {
                    children.push(CstElement::Node(arg_list));
                }
                let span = Span::new(start, Span::from(access.span).end);
                folded = self.node(CstKind::ValueCallExpr, self.sorted(children), span);
                continue;
            }
            if !access.is_rule("member-name") {
                continue;
            }
            let name_node = access;
            let dot = self.first_token_index(
                Span::new(folded.span.end, name_node.span.start),
                TokenKind::Dot,
            );
            let name = self.first_token_index(Span::from(name_node.span), TokenKind::Ident);
            let member_name = self.leaf(CstKind::MemberName, name_node);
            let span = folded.span.cover(self.tokens[name].span);
            folded = self.node(
                CstKind::SlotExpr,
                vec![
                    CstElement::Node(folded),
                    CstElement::Token(dot),
                    CstElement::Token(name),
                    CstElement::Node(member_name),
                ],
                span,
            );
        }
        folded
    }

    fn build_vector(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        // `vector-items` invokes `trailing-list-of<expression, `,`>`; the
        // kernel substitutes the parametric body inline, so children are
        // flat `expression` nodes with no `list-of` wrapper to descend.
        let nested = node
            .children
            .iter()
            .find(|child| child.is_rule("vector-items"))
            .map(|items| {
                items
                    .children
                    .iter()
                    .filter(|child| child.is_rule("expression"))
                    .map(|expr| self.build_expr(expr))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.node_with_nested(CstKind::VectorExpr, node, nested)
    }

    fn build_list(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let nested = node
            .children
            .iter()
            .find(|child| child.is_rule("list-items"))
            .map(|items| {
                items
                    .children
                    .iter()
                    .filter(|child| child.is_rule("expression"))
                    .map(|expr| self.build_expr(expr))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.node_with_nested(CstKind::ListExpr, node, nested)
    }

    fn build_call(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let mut nested = Vec::new();
        // Only this call's own name: a call among its arguments names its
        // own callee.
        self.collect_child_roles(node, "call-name", CstKind::CallName, &mut nested);
        let mut excluded = Vec::new();
        for child in &node.children {
            let args = if child.is_rule("argument-list") {
                self.build_argument_list(child)
            } else if child.binding_name == Some("argument") {
                // The layer binds a whole expression as one argument.
                // Its descendants belong to that expression, even for a vector.
                let expr = self.build_expr(child);
                self.node(CstKind::ArgList, vec![CstElement::Node(expr)], child.span)
            } else {
                continue;
            };
            excluded.push(args.span);
            nested.push(args);
        }
        let mut children = self.direct_tokens(node.span, &excluded);
        children.extend(nested.into_iter().map(CstElement::Node));
        self.node(CstKind::CallExpr, self.sorted(children), node.span)
    }

    fn build_argument_list(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        // `argument-list` invokes `trailing-list-of<argument, `,`>`; the
        // kernel substitutes the parametric body inline, so children are
        // flat `argument` nodes with no `list-of` wrapper to descend.
        let mut nested = Vec::new();
        for arg in node
            .children
            .iter()
            .filter(|child| child.is_rule("argument"))
        {
            if let Some(child) = arg
                .children
                .iter()
                .find(|child| child.is_rule("keyword-argument"))
                .map(|keyword| self.build_keyword_arg(keyword))
                .or_else(|| {
                    arg.children
                        .iter()
                        .find(|child| child.is_rule("expression"))
                        .map(|expr| self.build_expr(expr))
                })
            {
                nested.push(child);
            }
        }
        self.node_with_nested(CstKind::ArgList, node, nested)
    }

    fn build_keyword_arg(&self, node: &InterpretedRuleNode<'_>) -> CstNode {
        let argument_keyword = node
            .children
            .iter()
            .find(|child| child.is_rule("argument-keyword"))
            .map(|keyword| self.leaf(CstKind::ArgumentKeyword, keyword));
        let expr = node
            .children
            .iter()
            .find(|child| child.is_rule("expression"))
            .map(|expr| self.build_expr(expr));
        let mut excluded = Vec::new();
        if let Some(argument_keyword) = &argument_keyword {
            excluded.push(argument_keyword.span);
        }
        if let Some(expr) = &expr {
            excluded.push(expr.span);
        }
        let mut children = self.direct_tokens(node.span, &excluded);
        if let Some(argument_keyword) = argument_keyword {
            children.push(CstElement::Node(argument_keyword));
        }
        if let Some(expr) = expr {
            children.push(CstElement::Node(expr));
        }
        self.node(CstKind::KeywordArg, self.sorted(children), node.span)
    }

    /// Collects a role leaf for each direct child of `node` matching
    /// `rule_name`. Unlike [`Self::collect_role_nodes`], it does not look
    /// into nested forms, which carry roles of their own.
    fn collect_child_roles(
        &self,
        node: &InterpretedRuleNode<'_>,
        rule_name: &str,
        kind: CstKind,
        out: &mut Vec<CstNode>,
    ) {
        out.extend(
            node.children
                .iter()
                .filter(|child| child.is_rule(rule_name))
                .map(|child| self.leaf(kind, child)),
        );
    }

    /// Collects a role leaf for every node matching `rule_name` anywhere
    /// under `node`, for a role nested within the form's own syntax (a let
    /// pattern's names, a parameter list's names).
    fn collect_role_nodes(
        &self,
        node: &InterpretedRuleNode<'_>,
        rule_name: &str,
        kind: CstKind,
        out: &mut Vec<CstNode>,
    ) {
        if node.is_rule(rule_name) {
            out.push(self.leaf(kind, node));
            return;
        }
        for child in &node.children {
            self.collect_role_nodes(child, rule_name, kind, out);
        }
    }

    fn collect_type_roles_from_rule_children(
        &self,
        node: &InterpretedRuleNode<'_>,
        rule_names: &[&str],
        out: &mut Vec<CstNode>,
    ) {
        for child in &node.children {
            if child.name().is_some_and(|name| rule_names.contains(&name)) {
                self.collect_annotation_type_roles(child, out);
            }
        }
    }

    fn collect_annotation_type_roles(
        &self,
        node: &InterpretedRuleNode<'_>,
        out: &mut Vec<CstNode>,
    ) {
        match node.name().unwrap_or("") {
            "class-object-annotation-type" => {
                out.push(self.leaf(CstKind::ClassObjectAnnotationType, node));
                return;
            }
            "annotation-type" => {
                out.push(self.leaf(CstKind::AnnotationType, node));
                return;
            }
            _ => {}
        }
        for child in &node.children {
            self.collect_annotation_type_roles(child, out);
        }
    }

    fn node_with_nested(
        &self,
        kind: CstKind,
        source: &InterpretedRuleNode<'_>,
        nested: Vec<CstNode>,
    ) -> CstNode {
        self.node_with_nested_and_roles(kind, source, nested, Vec::new())
    }

    fn node_with_nested_and_roles(
        &self,
        kind: CstKind,
        source: &InterpretedRuleNode<'_>,
        nested: Vec<CstNode>,
        roles: Vec<CstNode>,
    ) -> CstNode {
        let excluded = nested.iter().map(|node| node.span).collect::<Vec<_>>();
        let mut children = self.direct_tokens(source.span, &excluded);
        children.extend(roles.into_iter().map(CstElement::Node));
        children.extend(nested.into_iter().map(CstElement::Node));
        self.node(kind, self.sorted(children), source.span)
    }

    fn leaf(&self, kind: CstKind, node: &InterpretedRuleNode<'_>) -> CstNode {
        self.node(kind, self.direct_tokens(node.span, &[]), node.span)
    }

    fn error_node(&self, span: impl Into<Span>) -> CstNode {
        let span = span.into();
        self.node(CstKind::Error, self.direct_tokens(span, &[]), span)
    }

    fn node(&self, kind: CstKind, children: Vec<CstElement>, fallback: impl Into<Span>) -> CstNode {
        CstNode::from_children(
            self.source_file,
            kind,
            children,
            &self.tokens,
            self.source,
            fallback.into(),
        )
    }

    /// Returns the tokens contained in `span`, with their indices.
    ///
    /// Tokens are in source order, so only the run that starts inside
    /// `span` can be contained in it. Finding that run by binary search
    /// keeps each lookup proportional to the span rather than to the
    /// file; scanning every token made projection quadratic.
    fn tokens_in(&self, span: Span) -> impl Iterator<Item = (usize, &Token)> {
        let first = self
            .tokens
            .partition_point(|token| token.span.start < span.start);
        (first..)
            .zip(&self.tokens[first..])
            .take_while(move |(_, token)| token.span.start <= span.end)
            .filter(move |(_, token)| span_contains(span, token.span))
    }

    fn direct_tokens(&self, span: impl Into<Span>, excluded: &[Span]) -> Vec<CstElement> {
        let span = span.into();
        self.tokens_in(span)
            .filter(|(_, token)| !token.kind.is_trivia())
            .filter(|(_, token)| {
                !excluded
                    .iter()
                    .any(|excluded| span_contains(*excluded, token.span))
            })
            .map(|(index, _)| CstElement::Token(index))
            .collect()
    }

    fn first_token_index(&self, span: impl Into<Span>, kind: TokenKind) -> usize {
        self.tokens_in(span.into())
            .find(|(_, token)| token.kind == kind)
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    fn first_operator_token(&self, span: impl Into<Span>) -> usize {
        self.tokens_in(span.into())
            .find(|(_, token)| token.kind.is_infix_operator())
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    fn sorted(&self, mut children: Vec<CstElement>) -> Vec<CstElement> {
        children.sort_by_key(|child| self.element_span(child).start);
        children
    }

    fn element_span(&self, child: &CstElement) -> Span {
        match child {
            CstElement::Node(node) => node.span,
            CstElement::Token(index) => self.tokens[*index].span,
        }
    }

    fn is_expr_rule(&self, rule: &str) -> bool {
        is_expression_rule(rule) && rule != "expression"
    }
}

fn span_contains(outer: impl Into<Span>, inner: impl Into<Span>) -> bool {
    let outer = outer.into();
    let inner = inner.into();
    outer.start <= inner.start
        && (inner.end <= outer.end || inner.start == inner.end && inner.start <= outer.end)
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;
    use crate::grammar_frontend::interpreter::compile_base_loko_grammar;

    fn disagreements_with(source: &str, tokens: &[Token]) -> Vec<(String, String)> {
        let grammar = compile_base_loko_grammar();
        let report = arbeto::interpret_region_recovering(&grammar, "source-file", source, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let root = report.root.expect("source parses");
        lexer_disagreements(&root, tokens, source)
            .into_iter()
            .map(|diagnostic| {
                assert_eq!(diagnostic.code, DiagnosticCode::SyntaxLexerDisagreement);
                let arg = |name: &str| {
                    diagnostic
                        .args
                        .iter()
                        .find(|arg| arg.name == name)
                        .map(|arg| arg.value.render())
                        .expect("argument is present")
                };
                (arg("grammar"), arg("lexer"))
            })
            .collect()
    }

    #[test]
    fn lexer_agrees_with_grammar_on_names_and_numbers() {
        let source = "define function main()\n  let x-1 = #t-1;\n  let y = end-2;\n  \
                      f(foo-1: #:k-2, 7i32-1, <z-3?>, x-)\nend;";
        assert!(disagreements_with(source, &syntax::lex(source)).is_empty());
    }

    /// The source text of each `kind` role of every `CallExpr` in `node`,
    /// outermost call first.
    fn call_roles(source: &str, node: &CstNode, out: &mut Vec<Vec<String>>) {
        if node.kind == CstKind::CallExpr {
            out.push(
                node.child_nodes(CstKind::CallName)
                    .map(|name| source[name.span.start..name.span.end].to_string())
                    .collect(),
            );
        }
        for child in &node.children {
            if let CstElement::Node(child) = child {
                call_roles(source, child, out);
            }
        }
    }

    #[test]
    fn a_form_takes_only_its_own_name_roles() {
        let source = "define function main()\n  f(g(1))\nend;";
        let tree = crate::grammar_frontend::parse_file(SourceFileId::ANONYMOUS, source).syntax;
        assert_eq!(tree.diagnostics, Vec::new());
        let mut calls = Vec::new();
        call_roles(source, &tree.root, &mut calls);
        assert_eq!(calls, [vec!["f".to_string()], vec!["g".to_string()]]);
    }

    #[test]
    fn split_names_are_internal_errors_not_truncation() {
        let source = "define function main()\n  x-1 + 2\nend;";
        // Rebuild the token stream the way the lexer once split `x-1`:
        // `x`, `-`, `1`. The grammar still reads the one name `x-1`.
        let start = source.find("x-1").expect("name is present");
        let mut tokens = syntax::lex(source);
        let index = tokens
            .iter()
            .position(|token| token.span.start == start)
            .expect("name token is present");
        tokens.splice(
            index..=index,
            [
                (TokenKind::Ident, start, start + 1),
                (TokenKind::Minus, start + 1, start + 2),
                (TokenKind::Number, start + 2, start + 3),
            ]
            .map(|(kind, start, end)| Token {
                kind,
                span: Span::new(start, end),
            }),
        );

        assert_eq!(
            disagreements_with(source, &tokens),
            [("x-1".to_string(), "x".to_string())]
        );
    }
}
