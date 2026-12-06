//! Stage dumps (syntax, AST, semantic IR, MOP, EOP) and human-readable label formatters.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use execution_tape::vm::TrapInfo;

use crate::diagnostic::DiagnosticCode;
use crate::grammar_frontend;
use crate::incremental::QueryArtifact;
use crate::runtime as runtime_bridge;
use crate::syntax::{CstElement, CstNode, SyntaxTree};
use crate::{ast, lower, sem, typing};
use interloko_runtime::{self as runtime, HostObjectKind};

use super::*;

/// Stable diagnostic code for a runtime trap: the Loko condition's own code
/// when it has one, otherwise [`DiagnosticCode::RuntimeTrap`].
pub(super) const fn trap_code(trap: &TrapInfo) -> DiagnosticCode {
    match loko_trap(trap) {
        Some(condition) => condition.diagnostic_code(),
        None => DiagnosticCode::RuntimeTrap,
    }
}

/// Stage that can be rendered as a text dump.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DumpStage {
    /// CST/syntax dump.
    Syntax,
    /// AST dump.
    Ast,
    /// Semantic IR dump.
    Sem,
    /// Metaobject protocol summary.
    Mop,
    /// Environment object protocol summary.
    Eop,
    /// Lowered executable IR dump.
    Lowered,
    /// `execution_tape` disassembly.
    Tape,
    /// Soft typing configuration and decisions.
    Typing,
    /// Flow types of every binding and definition result, with reasons.
    Types,
    /// All stage dumps.
    All,
}

pub(super) const fn host_value_kind_label(kind: sem::HostValueKind) -> &'static str {
    match kind {
        sem::HostValueKind::Integer => "integer",
        sem::HostValueKind::Float => "float",
        sem::HostValueKind::I32 => "i32",
        sem::HostValueKind::U32 => "u32",
        sem::HostValueKind::SingleFloat => "single-float",
        sem::HostValueKind::Boolean => "boolean",
        sem::HostValueKind::String => "string",
    }
}

pub(super) fn dump_syntax(tree: &SyntaxTree) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "syntax {} ({})", tree.source_file, tree.source.len());
    dump_cst_node(&mut out, tree, &tree.root, 0);
    out
}

pub(super) fn dump_cst_node(out: &mut String, tree: &SyntaxTree, node: &CstNode, indent: usize) {
    indent_line(out, indent);
    let _ = writeln!(
        out,
        "{:?} {} span={}..{}",
        node.kind, node.id, node.span.start, node.span.end
    );
    for child in &node.children {
        match child {
            CstElement::Node(child) => dump_cst_node(out, tree, child, indent + 2),
            CstElement::Token(index) => {
                let token = tree.tokens[*index];
                if token.kind.is_trivia() {
                    continue;
                }
                indent_line(out, indent + 2);
                let _ = writeln!(
                    out,
                    "token {:?} {:?} span={}..{}",
                    token.kind,
                    token.text(&tree.source),
                    token.span.start,
                    token.span.end
                );
            }
        }
    }
}

pub(super) fn dump_ast(module: &ast::Module) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "ast {}", module.source_file);
    for class in &module.classes {
        let superclass = class.superclass.as_deref().unwrap_or("<object>");
        let _ = writeln!(
            out,
            "class {} {} {} superclass={superclass}",
            class.id, class.definition, class.name
        );
        for slot in &class.slots {
            let type_name = slot
                .type_annotation
                .as_ref()
                .map_or_else(|| "<object>".into(), ToString::to_string);
            let init_keyword = slot.init_keyword.as_deref().unwrap_or(&slot.name);
            let required = if slot.required_init_keyword {
                " required"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  {} {} {} {} :: {} init-keyword: {}:{} allocation={} mutability={}",
                ast_slot_mutability_prefix(slot.mutability),
                slot.id,
                slot.definition,
                slot.name,
                type_name,
                init_keyword,
                required,
                ast_slot_allocation_label(slot.allocation),
                ast_slot_mutability_label(slot.mutability)
            );
            if let Some(init) = &slot.init {
                indent_line(&mut out, 4);
                let _ = writeln!(out, "{}", init.kind.label());
                dump_ast_expr(&mut out, &init.value, 6);
            }
        }
    }
    for generic in &module.generics {
        let _ = writeln!(
            out,
            "generic {} {} {}({})",
            generic.id,
            generic.definition,
            generic.name,
            with_keywords(
                generic.params.iter().map(dump_generic_param).collect(),
                &generic.keywords
            )
        );
        dump_keyword_defaults(&mut out, &generic.keywords);
        if let Some(return_type) = &generic.return_type {
            indent_line(&mut out, 2);
            let _ = writeln!(out, "returns {}", dump_result_annotation(return_type));
        }
    }
    for method in &module.methods {
        let params = method
            .params
            .iter()
            .map(|param| match &param.specializer {
                Some(specializer) => format!("{} :: {specializer}", param.name),
                None => format!("{} :: ", param.name),
            })
            .collect::<Vec<_>>();
        let params = with_keywords(params, &method.keywords);
        let _ = writeln!(
            out,
            "method {} {} {}({params})",
            method.id, method.definition, method.name
        );
        dump_keyword_defaults(&mut out, &method.keywords);
        if let Some(return_type) = &method.return_type {
            indent_line(&mut out, 2);
            let _ = writeln!(out, "returns {}", dump_result_annotation(return_type));
        }
        dump_ast_block(&mut out, &method.body, 2);
    }
    for function in &module.functions {
        let _ = writeln!(
            out,
            "function {} {} {}({})",
            function.id,
            function.definition,
            function.name,
            with_keywords(
                function.params.iter().map(dump_function_param).collect(),
                &function.keywords
            )
        );
        dump_keyword_defaults(&mut out, &function.keywords);
        if let Some(return_type) = &function.return_type {
            indent_line(&mut out, 2);
            let _ = writeln!(out, "returns {}", dump_result_annotation(return_type));
        }
        dump_ast_block(&mut out, &function.body, 2);
    }
    out
}

/// `params` joined, then `#key` and `keywords`, as source writes a
/// parameter list.
pub(super) fn with_keywords(mut params: Vec<String>, keywords: &[ast::KeywordParam]) -> String {
    if let Some((first, rest)) = keywords.split_first() {
        params.push(format!("#key {}", dump_keyword_param(first)));
        params.extend(rest.iter().map(dump_keyword_param));
    }
    params.join(", ")
}

pub(super) fn dump_keyword_param(keyword: &ast::KeywordParam) -> String {
    let mut text = keyword.type_annotation.as_ref().map_or_else(
        || keyword.name.clone(),
        |annotation| format!("{} :: {}", keyword.name, dump_type_annotation(annotation)),
    );
    if keyword.default.is_some() {
        text.push_str(" = ...");
    }
    text
}

/// Each keyword's default expression, under the definition line.
pub(super) fn dump_keyword_defaults(out: &mut String, keywords: &[ast::KeywordParam]) {
    for keyword in keywords {
        if let Some(default) = &keyword.default {
            indent_line(out, 2);
            let _ = writeln!(out, "#key {} default", keyword.name);
            dump_ast_expr(out, default, 4);
        }
    }
}

pub(super) fn dump_generic_param(param: &ast::GenericParam) -> String {
    param.type_annotation.as_ref().map_or_else(
        || param.name.clone(),
        |annotation| format!("{} :: {}", param.name, dump_type_annotation(annotation)),
    )
}

pub(super) fn dump_function_param(param: &ast::FunctionParam) -> String {
    param.type_annotation.as_ref().map_or_else(
        || param.name.clone(),
        |annotation| format!("{} :: {}", param.name, dump_type_annotation(annotation)),
    )
}

/// Names the values an `instance?` test of a limited integer type admits:
/// `<i32>` and `<u32>` by name, which the test cannot tell apart from an
/// equal `limited(<integer>, ...)`.
pub(super) fn range_test_name(range: interloko_model::types::IntRange) -> String {
    range.limited().map_or_else(
        || sem::limited_type_name(range),
        |limited| limited.name().into(),
    )
}

pub(super) fn dump_type_annotation(annotation: &ast::TypeExpr) -> String {
    annotation.to_string()
}

pub(super) fn dump_result_annotation(annotation: &ast::ResultAnnotation) -> String {
    annotation.to_string()
}

pub(super) fn ast_slot_allocation_label(allocation: ast::SlotAllocation) -> &'static str {
    match allocation {
        ast::SlotAllocation::Instance => "instance",
    }
}

pub(super) fn ast_slot_mutability_prefix(mutability: ast::SlotMutability) -> &'static str {
    match mutability {
        ast::SlotMutability::Mutable => "slot",
        ast::SlotMutability::Constant => "constant slot",
    }
}

pub(super) fn ast_slot_mutability_label(mutability: ast::SlotMutability) -> &'static str {
    match mutability {
        ast::SlotMutability::Mutable => "mutable",
        ast::SlotMutability::Constant => "constant",
    }
}

pub(super) fn dump_ast_block(out: &mut String, block: &ast::Block, indent: usize) {
    indent_line(out, indent);
    let _ = writeln!(out, "block {}", block.id);
    for statement in &block.statements {
        indent_line(out, indent + 2);
        match statement {
            ast::Statement::Let(binding) => {
                let _ = writeln!(
                    out,
                    "let {} {} {}",
                    binding.id, binding.definition, binding.name
                );
                dump_ast_expr(out, &binding.value, indent + 4);
            }
            ast::Statement::Expr(expr) => {
                let _ = writeln!(out, "effect");
                dump_ast_expr(out, expr, indent + 4);
            }
            ast::Statement::Local(methods) => {
                let _ = writeln!(out, "local methods={}", methods.len());
                for method in methods {
                    indent_line(out, indent + 4);
                    let _ = writeln!(out, "method {} {}", method.definition, method.name);
                    dump_ast_expr(out, &method.function, indent + 6);
                }
            }
        }
    }
    indent_line(out, indent + 2);
    let _ = writeln!(out, "result");
    dump_ast_expr(out, &block.result, indent + 4);
}

pub(super) const fn ast_loop_label(kind: ast::LoopKind) -> &'static str {
    match kind {
        ast::LoopKind::While => "while",
        ast::LoopKind::Until => "until",
    }
}

pub(super) const fn sem_loop_label(kind: sem::LoopKind) -> &'static str {
    match kind {
        sem::LoopKind::While => "while",
        sem::LoopKind::Until => "until",
    }
}

/// Dumps a conditional's arms, each a test and a body, then its default
/// body under `default_label` (`else` or `otherwise`).
pub(super) fn dump_ast_arms(
    out: &mut String,
    arms: &[ast::CondArm],
    default: Option<&ast::Block>,
    default_label: &str,
    indent: usize,
) {
    for arm in arms {
        indent_line(out, indent + 2);
        let _ = writeln!(out, "test");
        dump_ast_expr(out, &arm.test, indent + 4);
        indent_line(out, indent + 2);
        let _ = writeln!(out, "body");
        dump_ast_block(out, &arm.body, indent + 4);
    }
    if let Some(default) = default {
        indent_line(out, indent + 2);
        let _ = writeln!(out, "{default_label}");
        dump_ast_block(out, default, indent + 4);
    }
}

pub(super) fn dump_ast_expr(out: &mut String, expr: &ast::Expr, indent: usize) {
    indent_line(out, indent);
    match expr {
        ast::Expr::Number { id, value, .. } => {
            let _ = writeln!(out, "{id} number {value}");
        }
        ast::Expr::Float { id, value, .. } => {
            let _ = writeln!(out, "{id} float {value}");
        }
        ast::Expr::Number32 { id, value, .. } => {
            let _ = writeln!(out, "{id} number32 {value}");
        }
        ast::Expr::Bool { id, value, .. } => {
            let _ = writeln!(out, "{id} bool {value}");
        }
        ast::Expr::String { id, value, .. } => {
            let _ = writeln!(out, "{id} string {:?}", value);
        }
        ast::Expr::Character { id, value, .. } => {
            let _ = writeln!(out, "{id} character {:?}", value);
        }
        ast::Expr::Symbol { id, name, .. } => {
            let _ = writeln!(out, "{id} symbol #{name}");
        }
        ast::Expr::Vector { id, elements, .. } => {
            let _ = writeln!(out, "{id} vector elements={}", elements.len());
            for element in elements {
                dump_ast_expr(out, element, indent + 2);
            }
        }
        ast::Expr::Function {
            id,
            params,
            return_type,
            body,
            ..
        } => {
            let return_type = return_type
                .as_ref()
                .map_or_else(|| "inferred".into(), dump_result_annotation);
            let _ = writeln!(
                out,
                "{id} function params={} return={return_type}",
                params.len()
            );
            dump_ast_block(out, body, indent + 2);
        }
        ast::Expr::Name { id, name, .. } => {
            let _ = writeln!(out, "{id} name {name}");
        }
        ast::Expr::ClassName { id, class_name, .. } => {
            let _ = writeln!(out, "{id} class-name {class_name}");
        }
        ast::Expr::TypeLiteral { id, target, .. } => {
            let _ = writeln!(out, "{id} type {target}");
        }
        ast::Expr::Cast {
            id, target, value, ..
        } => {
            let _ = writeln!(out, "{id} as {target}");
            dump_ast_expr(out, value, indent + 2);
        }
        ast::Expr::Call {
            id,
            callee,
            args,
            keywords,
            ..
        } => {
            let _ = writeln!(out, "{id} call {callee}");
            for arg in args {
                dump_ast_expr(out, arg, indent + 2);
            }
            for keyword in keywords {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "keyword {} {}", keyword.id, keyword.name);
                dump_ast_expr(out, &keyword.value, indent + 4);
            }
        }
        ast::Expr::ValueCall {
            id,
            callee,
            args,
            keywords,
            ..
        } => {
            let _ = writeln!(out, "{id} value-call");
            dump_ast_expr(out, callee, indent + 2);
            for arg in args {
                dump_ast_expr(out, arg, indent + 2);
            }
            for keyword in keywords {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "keyword {} {}", keyword.id, keyword.name);
                dump_ast_expr(out, &keyword.value, indent + 4);
            }
        }
        ast::Expr::Signal { id, condition, .. } => {
            let _ = writeln!(out, "{id} signal");
            dump_ast_expr(out, condition, indent + 2);
        }
        ast::Expr::MakeObject {
            id, class, fields, ..
        } => {
            let _ = writeln!(out, "{id} make");
            dump_ast_expr(out, class, indent + 2);
            for field in fields {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "field {} {}", field.id, field.name);
                dump_ast_expr(out, &field.value, indent + 4);
            }
        }
        ast::Expr::SlotRead {
            id, receiver, slot, ..
        } => {
            let _ = writeln!(out, "{id} slot {slot}");
            dump_ast_expr(out, receiver, indent + 2);
        }
        ast::Expr::SlotAssign {
            id,
            receiver,
            slot,
            value,
            ..
        } => {
            let _ = writeln!(out, "{id} slot-assign {slot}");
            dump_ast_expr(out, receiver, indent + 2);
            dump_ast_expr(out, value, indent + 2);
        }
        ast::Expr::Assign {
            id, name, value, ..
        } => {
            let _ = writeln!(out, "{id} assign {name}");
            dump_ast_expr(out, value, indent + 2);
        }
        ast::Expr::Loop {
            id,
            kind,
            test,
            body,
            ..
        } => {
            let _ = writeln!(out, "{id} loop {}", ast_loop_label(*kind));
            dump_ast_expr(out, test, indent + 2);
            dump_ast_block(out, body, indent + 2);
        }
        ast::Expr::For {
            id, clauses, body, ..
        } => {
            let names = clauses
                .iter()
                .map(|clause| clause.binding().name.as_str())
                .collect::<Vec<_>>();
            let _ = writeln!(out, "{id} for {}", names.join(", "));
            for clause in clauses {
                match clause {
                    ast::ForClause::Numeric(clause) => {
                        indent_line(out, indent + 2);
                        let _ = writeln!(out, "{} from", clause.binding.name);
                        dump_ast_expr(out, &clause.start, indent + 4);
                        if let Some((bound, value)) = &clause.bound {
                            indent_line(out, indent + 2);
                            let _ = writeln!(out, "{}", bound.word());
                            dump_ast_expr(out, value, indent + 4);
                        }
                        if let Some(step) = &clause.step {
                            indent_line(out, indent + 2);
                            let _ = writeln!(out, "by");
                            dump_ast_expr(out, step, indent + 4);
                        }
                    }
                    ast::ForClause::Collection(clause) => {
                        indent_line(out, indent + 2);
                        let _ = writeln!(out, "{} in", clause.binding.name);
                        dump_ast_expr(out, &clause.collection, indent + 4);
                    }
                }
            }
            dump_ast_block(out, body, indent + 2);
        }
        ast::Expr::Binary {
            id, op, lhs, rhs, ..
        } => {
            let _ = writeln!(out, "{id} binary {op:?}");
            dump_ast_expr(out, lhs, indent + 2);
            dump_ast_expr(out, rhs, indent + 2);
        }
        ast::Expr::UnaryMinus { id, expr, .. } => {
            let _ = writeln!(out, "{id} unary Minus");
            dump_ast_expr(out, expr, indent + 2);
        }
        ast::Expr::Compare {
            id, op, lhs, rhs, ..
        } => {
            let _ = writeln!(out, "{id} compare {op:?}");
            dump_ast_expr(out, lhs, indent + 2);
            dump_ast_expr(out, rhs, indent + 2);
        }
        ast::Expr::Identical { id, lhs, rhs, .. } => {
            let _ = writeln!(out, "{id} identical");
            dump_ast_expr(out, lhs, indent + 2);
            dump_ast_expr(out, rhs, indent + 2);
        }
        ast::Expr::Or { id, lhs, rhs, .. } => {
            let _ = writeln!(out, "{id} or");
            dump_ast_expr(out, lhs, indent + 2);
            dump_ast_expr(out, rhs, indent + 2);
        }
        ast::Expr::If {
            id,
            arms,
            else_body,
            ..
        } => {
            let _ = writeln!(out, "{id} if");
            dump_ast_arms(out, arms, else_body.as_deref(), "else", indent);
        }
        ast::Expr::Unless {
            id,
            condition,
            body,
            ..
        } => {
            let _ = writeln!(out, "{id} unless");
            indent_line(out, indent + 2);
            let _ = writeln!(out, "test");
            dump_ast_expr(out, condition, indent + 4);
            indent_line(out, indent + 2);
            let _ = writeln!(out, "body");
            dump_ast_block(out, body, indent + 4);
        }
        ast::Expr::Case {
            id,
            arms,
            otherwise,
            ..
        } => {
            let _ = writeln!(out, "{id} case");
            dump_ast_arms(out, arms, otherwise.as_deref(), "otherwise", indent);
        }
        ast::Expr::Select {
            id,
            target,
            test,
            arms,
            otherwise,
            ..
        } => {
            let _ = writeln!(out, "{id} select");
            indent_line(out, indent + 2);
            let _ = writeln!(out, "target");
            dump_ast_expr(out, target, indent + 4);
            if let Some(test) = test {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "by");
                dump_ast_expr(out, test, indent + 4);
            }
            for arm in arms {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "keys");
                for key in &arm.keys {
                    dump_ast_expr(out, key, indent + 4);
                }
                indent_line(out, indent + 2);
                let _ = writeln!(out, "body");
                dump_ast_block(out, &arm.body, indent + 4);
            }
            if let Some(otherwise) = otherwise {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "otherwise");
                dump_ast_block(out, otherwise, indent + 4);
            }
        }
        ast::Expr::Handle {
            id, body, restart, ..
        } => {
            let _ = writeln!(out, "{id} handle");
            indent_line(out, indent + 2);
            let _ = writeln!(out, "body");
            dump_ast_expr(out, body, indent + 4);
            indent_line(out, indent + 2);
            if let Some(condition_name) = &restart.condition_name {
                let _ = writeln!(
                    out,
                    "restart {} {condition_name} :: {}",
                    restart.id, restart.class_name
                );
            } else {
                let _ = writeln!(out, "restart {} {}", restart.id, restart.class_name);
            }
            if let Some(guard) = &restart.guard {
                indent_line(out, indent + 4);
                let _ = writeln!(out, "when");
                dump_ast_expr(out, guard, indent + 6);
            }
            dump_ast_expr(out, &restart.body, indent + 4);
        }
        ast::Expr::Block {
            id,
            exit,
            body,
            cleanup,
            ..
        } => {
            match exit {
                Some(exit) => {
                    let _ = writeln!(out, "{id} block-expr exit {} {}", exit.id, exit.name);
                }
                None => {
                    let _ = writeln!(out, "{id} block-expr");
                }
            }
            indent_line(out, indent + 2);
            let _ = writeln!(out, "body");
            dump_ast_block(out, body, indent + 4);
            if let Some(cleanup) = cleanup {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "cleanup");
                dump_ast_block(out, cleanup, indent + 4);
            }
        }
        ast::Expr::Error { id, .. } => {
            let _ = writeln!(out, "{id} error");
        }
    }
}

/// Labels a class's sealing and abstractness, as `sealing=sealed
/// abstract=yes`.
pub(super) fn sem_class_sealing_label(class: &sem::Class) -> String {
    format!(
        "sealing={} abstract={}",
        class.sealing.as_str(),
        if class.is_abstract { "yes" } else { "no" }
    )
}

pub(super) fn dump_sem(module: &sem::Module) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "sem {}", module.source_file);
    for class in &module.classes {
        let superclass = sem_superclass_label(module, class.superclass);
        let superclass_chain = sem_superclass_chain_label(module, class.id);
        let _ = writeln!(
            out,
            "class c{} {} {} origin={} superclass={superclass} chain={superclass_chain} finalized={} direct-slots={} effective-slots={} init-plan={} {}",
            class.id.0,
            class.definition,
            class.name,
            sem_class_origin_label(class.origin),
            class.finalized,
            class.direct_slots.len(),
            class.effective_slots.len(),
            sem_initialization_plan_summary(module, class),
            sem_class_sealing_label(class)
        );
        for slot in &class.direct_slots {
            let _ = writeln!(
                out,
                "  direct slot s{} {} {} :: {} origin={} accessor {} init-keyword: {}:{} init-value={} allocation={} mutability={} runtime={}",
                slot.id.0,
                slot.definition,
                slot.name,
                slot.type_name,
                sem_slot_origin_label(slot.origin),
                slot.accessor.definition,
                slot.init_keyword,
                if slot.required_init_keyword {
                    " required"
                } else {
                    ""
                },
                sem_slot_init_value_label(slot),
                sem_slot_allocation_label(slot.allocation),
                sem_slot_mutability_label(slot.mutability),
                sem_runtime_repr(slot.kind)
            );
            if let Some(initializer) = &slot.initializer {
                let _ = writeln!(out, "    default code");
                dump_sem_locals(module, &mut out, &initializer.locals, 6);
                dump_sem_expr(&mut out, &initializer.value, 6);
            }
        }
        for slot in &class.effective_slots {
            let source = if slot.source_class == class.id {
                "direct"
            } else {
                "inherited"
            };
            let _ = writeln!(
                out,
                "  effective slot s{} {} {} :: {} source={} c{}.s{} origin={} accessor {} reads c{}.s{} init-keyword: {}:{} init-value={} allocation={} mutability={} runtime={}",
                slot.id.0,
                slot.definition,
                slot.name,
                slot.type_name,
                source,
                slot.source_class.0,
                slot.source_slot.0,
                sem_slot_origin_label(slot.origin),
                slot.accessor.definition,
                slot.accessor.class.0,
                slot.accessor.slot.0,
                slot.init_keyword,
                if slot.required_init_keyword {
                    " required"
                } else {
                    ""
                },
                sem_effective_slot_init_value_label(slot),
                sem_slot_allocation_label(slot.allocation),
                sem_slot_mutability_label(slot.mutability),
                sem_runtime_repr(slot.kind)
            );
        }
        let _ = writeln!(out, "  initialization plan");
        for step in &class.initialization_plan.steps {
            let _ = writeln!(
                out,
                "    step s{} {}",
                step.slot.0,
                sem_initialization_step_detail(module, class, step)
            );
        }
    }
    for function in &module.host_functions {
        let _ = writeln!(
            out,
            "host-function h{} {}({}) result={}",
            function.id.0,
            function.name,
            sem_kind_list_label(module, &function.param_kinds),
            sem_kind_label(module, function.result_kind)
        );
    }
    for generic in &module.generics {
        let params = generic
            .params
            .iter()
            .zip(&generic.param_kinds)
            .map(|(name, kind)| match kind {
                Some(kind) => format!("{name}:{}", sem_kind_label(module, *kind)),
                None => format!("{name}:untyped"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let return_annotation = generic.return_annotation.as_ref().map_or_else(
            || "inferred".to_string(),
            |kinds| sem_kind_list_label(module, kinds),
        );
        let _ = writeln!(
            out,
            "generic g{} {} {}({params}) result={} return={return_annotation} dispatch-params={} origin={} sealing={}{}",
            generic.id.0,
            generic.definition,
            generic.name,
            sem_kind_list_label(module, &generic.result_kinds),
            dispatch_params_label(&generic.dispatch_params),
            sem_generic_origin_label(generic.origin),
            generic.sealing.as_str(),
            strict_label(generic.strict)
        );
    }
    for method in &module.methods {
        let return_annotation = method.return_annotation.as_ref().map_or_else(
            || "inferred".to_string(),
            |kinds| sem_kind_list_label(module, kinds),
        );
        let _ = writeln!(
            out,
            "method m{} {} generic=g{} specializers={} result={} return={return_annotation} origin={}{}",
            method.id.0,
            method.definition,
            method.generic.0,
            sem_specializer_vector_label(module, &method.specializers),
            sem_kind_list_label(module, &method.result_kinds),
            sem_method_origin_label(method.origin),
            strict_label(method.strict)
        );
        dump_sem_locals(module, &mut out, &method.locals, 2);
        dump_sem_block(&mut out, &method.body, 2);
    }
    for constant in &module.constants {
        let _ = writeln!(
            out,
            "constant k{} {} {} result={}{}",
            constant.id.0,
            constant.definition,
            constant.name,
            sem_kind_label(module, constant.result_kind),
            strict_label(constant.strict)
        );
        dump_sem_locals(module, &mut out, &constant.locals, 2);
        dump_sem_expr(&mut out, &constant.value, 2);
    }
    for closure in &module.closures {
        let params = closure
            .params
            .iter()
            .zip(&closure.param_kinds)
            .map(|(local, kind)| {
                let name = closure
                    .locals
                    .get(local.0 as usize)
                    .map_or("?", |local| local.name.as_str());
                format!("{name}:{}", sem_kind_label(module, *kind))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let return_annotation = closure.return_annotation.as_ref().map_or_else(
            || "inferred".to_string(),
            |kinds| sem_kind_list_label(module, kinds),
        );
        // What the closure took from the signature expected of it.
        let expected = closure
            .expected
            .as_ref()
            .map_or_else(String::new, |expected| {
                let taken = closure
                    .params
                    .iter()
                    .zip(&expected.params)
                    .filter(|(_, taken)| **taken)
                    .filter_map(|(local, _)| closure.locals.get(local.0 as usize))
                    .map(|local| local.name.as_str())
                    .chain(expected.results.then_some("results"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(" expected={taken}")
            });
        let _ = writeln!(
            out,
            "closure c{} ({params}) captures={} result={} return={return_annotation}{expected}",
            closure.id.0,
            closure.captures.len(),
            sem_kind_list_label(module, &closure.result_kinds)
        );
        for capture in &closure.captures {
            let _ = writeln!(
                out,
                "  capture c{} l{} {} {}{}",
                capture.id.0,
                capture.source.0,
                capture.name,
                sem_kind_label(module, capture.kind),
                if capture.shared { " shared" } else { "" }
            );
        }
        dump_sem_locals(module, &mut out, &closure.locals, 2);
        dump_sem_block(&mut out, &closure.body, 2);
    }
    for function in &module.functions {
        let params = function
            .params
            .iter()
            .zip(&function.param_kinds)
            .map(|(local, kind)| {
                let name = function
                    .locals
                    .get(local.0 as usize)
                    .map_or("?", |local| local.name.as_str());
                format!("{name}:{}", sem_kind_label(module, *kind))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let return_annotation = function.return_annotation.as_ref().map_or_else(
            || "inferred".to_string(),
            |kinds| sem_kind_list_label(module, kinds),
        );
        let _ = writeln!(
            out,
            "function f{} {} {}({params}) result={} return={return_annotation}{}",
            function.id.0,
            function.definition,
            function.name,
            sem_kind_list_label(module, &function.result_kinds),
            strict_label(function.strict)
        );
        dump_sem_locals(module, &mut out, &function.locals, 2);
        dump_sem_block(&mut out, &function.body, 2);
    }
    out
}

/// ` strict` for a definition declared `strict`, and nothing otherwise, so
/// dumps of code that never opts in are unchanged.
pub(super) const fn strict_label(strict: bool) -> &'static str {
    if strict { " strict" } else { "" }
}

pub(super) fn dump_mop(artifacts: &SessionArtifacts) -> String {
    let module = &artifacts.sem;
    let runtime = runtime_bridge::runtime_layout_from_sem(module);
    let mut out = String::new();
    let _ = writeln!(out, "mop {}", module.source_file);

    let _ = writeln!(out, "language environments:");
    let environment = &artifacts.grammar_parse.environment;
    let _ = writeln!(
        out,
        "  {} {} stack={}",
        environment.id,
        environment.name,
        grammar_stack_label(&artifacts.grammar_parse)
    );

    let _ = writeln!(out, "grammars:");
    for grammar in &artifacts.grammar_parse.grammars {
        let extends = if grammar.extends.is_empty() {
            "[]".to_string()
        } else {
            let mut out = String::from("[");
            for (index, id) in grammar.extends.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{id}");
            }
            out.push(']');
            out
        };
        let _ = writeln!(
            out,
            "  {} {} extends={} direct-rules={} effective-rules={}",
            grammar.id,
            grammar.name,
            extends,
            grammar.direct_rules.len(),
            grammar.effective_rules.len()
        );
    }

    let _ = writeln!(out, "grammar rules:");
    for rule in &artifacts.grammar_parse.rules {
        let _ = writeln!(
            out,
            "  {} {} grammar={} origin={} location={} expr=\"{}\" data={}",
            rule.id,
            rule.name,
            rule.grammar,
            rule.projection.origin,
            rule.projection.location,
            rule.expression,
            rule.expression_data
        );
    }

    let _ = writeln!(out, "effective grammar rules:");
    for rule in &artifacts.grammar_parse.effective_rules {
        let overridden = rule
            .overridden_rule
            .map_or_else(|| "none".to_string(), |rule| rule.to_string());
        let _ = writeln!(
            out,
            "  {} {} grammar={} selected={} selected-grammar={} resolution={} overridden={}",
            rule.id,
            rule.name,
            rule.grammar,
            rule.selected_rule,
            rule.selected_rule_grammar,
            rule.resolution.as_str(),
            overridden
        );
    }

    let _ = writeln!(out, "grammar activations:");
    for activation in &artifacts.grammar_parse.activations {
        let _ = writeln!(
            out,
            "  {} environment={} grammar={} span={}..{} root-rule={} reason=\"{}\"",
            activation.id,
            activation.environment,
            activation.grammar,
            activation.span.start,
            activation.span.end,
            activation.root_rule,
            activation.reason
        );
    }

    let _ = writeln!(out, "staged regions:");
    for region in &artifacts.grammar_parse.staged_regions {
        let _ = writeln!(
            out,
            "  {} adapter={} activation={} grammar={} driver={} oracle={} directive={}..{} span={}..{} forms={} materialized={:?} data={}",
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
            region.forms_data,
            region.materialized_source,
            region.data
        );
    }

    let _ = writeln!(out, "grammar diagnostics:");
    for fact in &artifacts.grammar_parse.grammar_diagnostics {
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

    let _ = writeln!(out, "classes:");
    for class in &module.classes {
        let runtime_class = runtime.class(class.id);
        let runtime_kind =
            runtime_class.map_or("missing", |class| runtime_object_kind_label(class.kind));
        let superclass = sem_superclass_label(module, class.superclass);
        let superclass_chain = sem_superclass_chain_label(module, class.id);
        let _ = writeln!(
            out,
            "  c{} {} {} origin={} superclass={superclass} chain={superclass_chain} finalized={} direct-slots={} effective-slots={} init-plan={} runtime={runtime_kind} {}",
            class.id.0,
            class.definition,
            class.name,
            sem_class_origin_label(class.origin),
            class.finalized,
            class.direct_slots.len(),
            class.effective_slots.len(),
            sem_initialization_plan_summary(module, class),
            sem_class_sealing_label(class)
        );
        let _ = writeln!(out, "    direct-slots:");
        for slot in &class.direct_slots {
            let _ = writeln!(
                out,
                "      slot s{} {} {} :: {} kind={} origin={} init-keyword: {}:{} init-value={} allocation={} mutability={} runtime={}",
                slot.id.0,
                slot.definition,
                slot.name,
                slot.type_name,
                sem_kind_label(module, slot.kind),
                sem_slot_origin_label(slot.origin),
                slot.init_keyword,
                if slot.required_init_keyword {
                    " required"
                } else {
                    ""
                },
                sem_slot_init_value_label(slot),
                sem_slot_allocation_label(slot.allocation),
                sem_slot_mutability_label(slot.mutability),
                sem_runtime_repr(slot.kind)
            );
            let _ = writeln!(
                out,
                "      accessor {} {}(c{}) -> {} reads c{}.s{}",
                slot.accessor.definition,
                slot.accessor.name,
                slot.accessor.class.0,
                sem_kind_label(module, slot.accessor.result_kind),
                slot.accessor.class.0,
                slot.accessor.slot.0
            );
        }
        let _ = writeln!(out, "    effective-slots:");
        for slot in &class.effective_slots {
            let runtime_slot = runtime_class.and_then(|class| class.slots.get(slot.id.0 as usize));
            let storage = runtime_slot.map_or("missing", |slot| {
                if slot.host_backed {
                    "host-backed"
                } else {
                    "native"
                }
            });
            let source = if slot.source_class == class.id {
                "direct"
            } else {
                "inherited"
            };
            let _ = writeln!(
                out,
                "      slot s{} {} {} :: {} kind={} source={} c{}.s{} origin={} storage={} init-keyword: {}:{} init-value={} allocation={} mutability={} runtime={}",
                slot.id.0,
                slot.definition,
                slot.name,
                slot.type_name,
                sem_kind_label(module, slot.kind),
                source,
                slot.source_class.0,
                slot.source_slot.0,
                sem_slot_origin_label(slot.origin),
                storage,
                slot.init_keyword,
                if slot.required_init_keyword {
                    " required"
                } else {
                    ""
                },
                sem_effective_slot_init_value_label(slot),
                sem_slot_allocation_label(slot.allocation),
                sem_slot_mutability_label(slot.mutability),
                sem_runtime_repr(slot.kind)
            );
            let _ = writeln!(
                out,
                "      accessor {} {}(c{}) -> {} reads c{}.s{}",
                slot.accessor.definition,
                slot.accessor.name,
                slot.accessor.class.0,
                sem_kind_label(module, slot.accessor.result_kind),
                slot.accessor.class.0,
                slot.accessor.slot.0
            );
        }
        let _ = writeln!(out, "    initialization-plan:");
        let _ = writeln!(
            out,
            "      accepted-keywords={}",
            sem_initialization_keywords(class)
        );
        let _ = writeln!(out, "      initialize-methods=deferred");
        for step in &class.initialization_plan.steps {
            let _ = writeln!(
                out,
                "      step s{} {}",
                step.slot.0,
                sem_initialization_step_detail(module, class, step)
            );
        }
    }

    let _ = writeln!(out, "generics:");
    for generic in &module.generics {
        let params = generic
            .params
            .iter()
            .zip(&generic.param_kinds)
            .map(|(name, kind)| match kind {
                Some(kind) => format!("{name}:{}", sem_kind_label(module, *kind)),
                None => format!("{name}:untyped"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "  g{} {} {}({params}) -> {} dispatch-params={} origin={}",
            generic.id.0,
            generic.definition,
            generic.name,
            sem_kind_list_label(module, &generic.result_kinds),
            dispatch_params_label(&generic.dispatch_params),
            sem_generic_origin_label(generic.origin)
        );
        for method in module
            .methods
            .iter()
            .filter(|method| method.generic == generic.id)
        {
            let _ = writeln!(
                out,
                "    method m{} {} specializers={} specializer-origins={} method-origin={} -> {} applicable={}",
                method.id.0,
                method.definition,
                sem_specializer_vector_label(module, &method.specializers),
                sem_specializer_origin_vector_label(module, &method.specializers),
                sem_method_origin_label(method.origin),
                sem_kind_list_label(module, &method.result_kinds),
                sem_dispatch_applicability_vector_label(module, &method.specializers)
            );
        }
    }

    out.push_str(&dump_mop_dispatch_table(module));
    out.push_str(&dump_mop_runtime_layout(artifacts));

    out
}

pub(super) fn dump_mop_dispatch_table(module: &sem::Module) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "dispatch table:");
    for generic in &module.generics {
        let _ = writeln!(out, "  g{} {}", generic.id.0, generic.name);
        for method in dispatch_methods(module, generic.id) {
            let _ = writeln!(
                out,
                "    m{} specializers={} specializer-origins={} method-origin={} applies-to={}",
                method.id.0,
                sem_specializer_vector_label(module, &method.specializers),
                sem_specializer_origin_vector_label(module, &method.specializers),
                sem_method_origin_label(method.origin),
                sem_dispatch_applicability_vector_label(module, &method.specializers)
            );
        }
    }
    out
}

pub(super) fn dump_mop_runtime_layout(artifacts: &SessionArtifacts) -> String {
    let module = &artifacts.sem;
    let runtime = runtime_bridge::runtime_layout_from_sem(module);
    let mut out = String::new();
    let _ = writeln!(out, "runtime layout:");
    for (index, class) in runtime.classes().iter().enumerate() {
        let sem_class = module.classes.get(index);
        let superclass = sem_superclass_label(module, class.superclass);
        let _ = writeln!(
            out,
            "  c{index} {} kind={} superclass={superclass}",
            class.name,
            runtime_object_kind_label(class.kind)
        );
        for (slot_index, slot) in class.slots.iter().enumerate() {
            let capability = slot.capability();
            let source = sem_class
                .and_then(|sem_class| {
                    sem_class
                        .effective_slots
                        .get(slot_index)
                        .map(|effective| sem_effective_slot_source_label(sem_class, effective))
                })
                .unwrap_or_else(|| "source=missing".into());
            let _ = writeln!(
                out,
                "    s{slot_index} {} kind={} storage={} readable={} writable={} write-rejection={} {source} runtime={}",
                slot.name,
                runtime_kind_label(module, slot.kind),
                runtime_slot_storage_label(capability.storage),
                capability.readable,
                capability.writable,
                runtime_slot_write_rejection_label(capability.write_rejection),
                runtime_repr(slot.kind)
            );
        }
    }
    out
}

pub(super) fn runtime_object_kind_label(kind: HostObjectKind) -> &'static str {
    match kind {
        HostObjectKind::Native => "native",
        HostObjectKind::BuiltinValue { .. } => "builtin-value",
        HostObjectKind::HostBacked => "host-backed",
    }
}

pub(super) fn runtime_slot_storage_label(storage: runtime::RuntimeSlotStorage) -> &'static str {
    match storage {
        runtime::RuntimeSlotStorage::Native => "native",
        runtime::RuntimeSlotStorage::HostBacked => "host-backed",
    }
}

pub(super) fn runtime_slot_write_rejection_label(
    rejection: Option<runtime::RuntimeSlotWriteRejection>,
) -> &'static str {
    match rejection {
        None => "none",
        Some(runtime::RuntimeSlotWriteRejection::ConstantSlot) => "constant-slot",
        Some(runtime::RuntimeSlotWriteRejection::HostBackedSlot) => "host-backed-slot",
        Some(runtime::RuntimeSlotWriteRejection::NonNativeObject) => "non-native-object",
    }
}

pub(super) fn dump_eop(artifacts: &SessionArtifacts) -> String {
    render_environment_objects(&artifacts.source, &artifacts.environment_objects())
}

pub(super) fn render_environment_objects(
    source: &SourceFile,
    objects: &[EnvironmentObject],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "eop {} {}", source.id, source.name);
    let _ = writeln!(out, "objects:");
    for object in objects {
        let _ = writeln!(out, "  object {}", object.id);
        let _ = writeln!(
            out,
            "    kind={} class={} origin={} storage={}",
            object.kind.as_str(),
            object.meta_class,
            object.origin.as_str(),
            object.storage.as_str()
        );
        let _ = writeln!(
            out,
            "    presentation title=\"{}\"",
            object.presentation.title
        );
        let _ = writeln!(out, "    source {}", render_source_facet(&object.source));
        let _ = writeln!(
            out,
            "    documentation {}",
            render_documentation_facet(&object.documentation)
        );
        let _ = writeln!(
            out,
            "    artifacts {}",
            render_artifact_facet(&object.artifacts)
        );
        let _ = writeln!(
            out,
            "    affordances {}",
            render_affordances(&object.affordances)
        );
        if let Some(execution) = &object.execution {
            let _ = writeln!(out, "    execution {}", execution.detail);
        }
        let _ = writeln!(out, "    inspection {}", object.inspection.detail);
    }
    out
}

pub(super) fn render_source_facet(source: &SourceFacet) -> String {
    let source_file = source.source_file.map_or_else(
        || "<none>".to_string(),
        |source_file| source_file.to_string(),
    );
    let definition = source
        .definition
        .map_or_else(|| "<none>".to_string(), |definition| definition.to_string());
    let span = source.span.map_or_else(
        || "<none>".to_string(),
        |span| format!("{}..{}", span.start, span.end),
    );
    format!("file={source_file} definition={definition} span={span}")
}

pub(super) fn render_documentation_facet(documentation: &DocumentationFacet) -> String {
    if documentation.lines.is_empty() {
        return "[]".into();
    }
    let mut out = String::new();
    out.push('[');
    for (index, line) in documentation.lines.iter().enumerate() {
        if index > 0 {
            out.push_str(" | ");
        }
        out.push_str(line);
    }
    out.push(']');
    out
}

pub(super) fn render_artifact_facet(artifacts: &ArtifactFacet) -> String {
    if artifacts.keys.is_empty() {
        return "[]".into();
    }
    let mut out = String::new();
    out.push('[');
    for (index, key) in artifacts.keys.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        let _ = write!(out, "{key}");
    }
    out.push(']');
    out
}

pub(super) fn dump_environment_object_stage(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
    stage: DumpStage,
) -> String {
    match stage {
        DumpStage::Sem => dump_sem_environment_object(artifacts, object),
        DumpStage::Lowered => dump_lowered_environment_object(artifacts, object),
        DumpStage::Tape => dump_tape_environment_object(artifacts, object),
        DumpStage::Mop => dump_mop_environment_object(artifacts, object),
        DumpStage::Eop => dump_environment_object_record(object),
        DumpStage::Typing => object.source.definition.map_or_else(
            || {
                format!(
                    "typing summary {}\nno typed definition\n",
                    object.id.as_str()
                )
            },
            |definition| artifacts.typing.dump_definition(&artifacts.sem, definition),
        ),
        DumpStage::Types => object.source.definition.map_or_else(
            || {
                format!(
                    "types summary {}\nno typed definition\n",
                    object.id.as_str()
                )
            },
            |definition| {
                let sites = artifacts.annotation_sites();
                artifacts
                    .typing
                    .dump_definition_types_with(&artifacts.sem, definition, &|anchor| {
                        annotation_label(&sites, anchor)
                    })
            },
        ),
        DumpStage::Syntax | DumpStage::Ast => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{} summary {}",
                dump_stage_name(stage),
                object.id.as_str()
            );
            let _ = writeln!(out, "kind: {}", object.kind.as_str());
            let _ = writeln!(out, "title: {}", object.presentation.title);
            let _ = writeln!(out, "source {}", render_source_facet(&object.source));
            let _ = writeln!(
                out,
                "documentation {}",
                render_documentation_facet(&object.documentation)
            );
            let _ = writeln!(out, "detail: {}", object.inspection.detail);
            out
        }
        DumpStage::All => {
            let mut out = String::new();
            for stage in [
                DumpStage::Syntax,
                DumpStage::Ast,
                DumpStage::Sem,
                DumpStage::Mop,
                DumpStage::Eop,
                DumpStage::Lowered,
                DumpStage::Tape,
                DumpStage::Typing,
            ] {
                out.push_str(&dump_environment_object_stage(artifacts, object, stage));
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
            }
            out
        }
    }
}

pub(super) fn dump_sem_environment_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "sem object {}", object.id.as_str());
    match object.kind {
        EnvironmentKind::Function => {
            if let Some(function) = object_index(object.id.as_str(), "function:f")
                .and_then(|index| artifacts.sem.functions.get(index))
            {
                let _ = writeln!(out, "kind: function");
                let _ = writeln!(out, "name: {}", function.name);
                let _ = writeln!(out, "definition: {}", function.definition);
                let _ = writeln!(
                    out,
                    "result: {}",
                    sem_kind_list_label(&artifacts.sem, &function.result_kinds)
                );
                let _ = writeln!(out, "params:");
                for local_id in &function.params {
                    if let Some(local) = function.locals.get(local_id.0 as usize) {
                        let _ = writeln!(
                            out,
                            "  l{} {}: {}",
                            local.id.0,
                            local.name,
                            sem_kind_label(&artifacts.sem, local.kind)
                        );
                    }
                }
                let _ = writeln!(out, "locals: {}", function.locals.len());
            } else {
                dump_environment_object_summary(object, &mut out);
            }
        }
        EnvironmentKind::Constant => {
            if let Some(constant) = object_index(object.id.as_str(), "constant:k")
                .and_then(|index| artifacts.sem.constants.get(index))
            {
                let _ = writeln!(out, "kind: constant");
                let _ = writeln!(out, "name: {}", constant.name);
                let _ = writeln!(out, "definition: {}", constant.definition);
                let _ = writeln!(
                    out,
                    "result: {}",
                    sem_kind_label(&artifacts.sem, constant.result_kind)
                );
                let _ = writeln!(out, "value:");
                dump_sem_expr(&mut out, &constant.value, 2);
            } else {
                dump_environment_object_summary(object, &mut out);
            }
        }
        EnvironmentKind::Method => {
            if let Some(method) = object_index(object.id.as_str(), "method:m")
                .and_then(|index| artifacts.sem.methods.get(index))
            {
                let generic = artifacts
                    .sem
                    .generics
                    .get(method.generic.0 as usize)
                    .map_or("<unknown>", |generic| generic.name.as_str());
                let specializers = method
                    .specializers
                    .iter()
                    .map(|specializer| match specializer {
                        Some(class) => class_label(&artifacts.sem, *class),
                        None => "<invalid>".to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "kind: method");
                let _ = writeln!(out, "generic: g{} {generic}", method.generic.0);
                let _ = writeln!(out, "definition: {}", method.definition);
                let _ = writeln!(out, "specializers: {specializers}");
                let _ = writeln!(
                    out,
                    "result: {}",
                    sem_kind_list_label(&artifacts.sem, &method.result_kinds)
                );
                let _ = writeln!(out, "locals: {}", method.locals.len());
            } else {
                dump_environment_object_summary(object, &mut out);
            }
        }
        EnvironmentKind::Generic => {
            if let Some(generic) = object_index(object.id.as_str(), "generic:g")
                .and_then(|index| artifacts.sem.generics.get(index))
            {
                let _ = writeln!(out, "kind: generic");
                let _ = writeln!(out, "name: {}", generic.name);
                let _ = writeln!(out, "definition: {}", generic.definition);
                let _ = writeln!(out, "arity: {}", generic.arity);
                let _ = writeln!(
                    out,
                    "dispatch-params: {}",
                    generic
                        .dispatch_params
                        .iter()
                        .map(|index| index.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                let _ = writeln!(out, "params:");
                for (name, kind) in generic.params.iter().zip(&generic.param_kinds) {
                    let kind = kind.map_or_else(
                        || "untyped".to_string(),
                        |kind| sem_kind_label(&artifacts.sem, kind),
                    );
                    let _ = writeln!(out, "  {name}: {kind}");
                }
                let _ = writeln!(out, "methods:");
                for method in artifacts
                    .sem
                    .methods
                    .iter()
                    .filter(|method| method.generic == generic.id)
                {
                    let _ = writeln!(out, "  method:m{}", method.id.0);
                }
            } else {
                dump_environment_object_summary(object, &mut out);
            }
        }
        EnvironmentKind::Class => {
            if let Some(class) = object_index(object.id.as_str(), "class:c")
                .and_then(|index| artifacts.sem.classes.get(index))
            {
                let _ = writeln!(out, "kind: class");
                let _ = writeln!(out, "name: {}", class.name);
                let _ = writeln!(out, "definition: {}", class.definition);
                let _ = writeln!(
                    out,
                    "superclass: {}",
                    class.superclass.map_or_else(
                        || "<none>".to_string(),
                        |id| class_label(&artifacts.sem, id)
                    )
                );
                let _ = writeln!(out, "direct-slots: {}", class.direct_slots.len());
                for slot in &class.direct_slots {
                    let _ = writeln!(out, "  s{} {} :: {}", slot.id.0, slot.name, slot.type_name);
                }
                let _ = writeln!(out, "effective-slots: {}", class.effective_slots.len());
                for slot in &class.effective_slots {
                    let _ = writeln!(out, "  s{} {} :: {}", slot.id.0, slot.name, slot.type_name);
                }
            } else {
                dump_environment_object_summary(object, &mut out);
            }
        }
        EnvironmentKind::DispatchSite => {
            if let Some(explanation) = artifacts.explain_dispatch_site(object.id.as_str()) {
                out.push_str(&explanation);
            } else {
                dump_environment_object_summary(object, &mut out);
            }
        }
        _ => dump_environment_object_summary(object, &mut out),
    }
    out
}

pub(super) fn dump_lowered_environment_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "lowered object {}", object.id.as_str());
    let Some(lowered) = &artifacts.lowered else {
        let _ = writeln!(out, "unavailable: {:?}", artifacts.lower_error);
        return out;
    };
    if let Some(function) = lowered_function_for_object(lowered, object) {
        let _ = writeln!(out, "fn l{} {}", function.id.0, function.name);
        let _ = writeln!(out, "kind: {}", lowered_function_kind_label(function.kind));
        let _ = writeln!(out, "params: {}", function.params.len());
        let _ = writeln!(out, "locals: {}", function.locals.len());
        let _ = writeln!(out, "instructions: {}", function.instructions.len());
    } else {
        dump_environment_object_summary(object, &mut out);
    }
    out
}

pub(super) fn dump_tape_environment_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "tape object {}", object.id.as_str());
    let Some(lowered) = &artifacts.lowered else {
        let _ = writeln!(out, "lowered unavailable: {:?}", artifacts.lower_error);
        return out;
    };
    let Some(tape) = &artifacts.tape else {
        let _ = writeln!(out, "tape unavailable: {:?}", artifacts.tape_error);
        return out;
    };
    if let Some(function) = lowered_function_for_object(lowered, object) {
        let tape_function = tape
            .functions
            .get(function.id.0 as usize)
            .map_or("missing".to_string(), |_| {
                format!("lowered-order-index {}", function.id.0)
            });
        let _ = writeln!(
            out,
            "lowered-function: l{} {}",
            function.id.0, function.name
        );
        let _ = writeln!(out, "tape-function: {tape_function}");
        let _ = writeln!(out, "instructions: {}", function.instructions.len());
    } else {
        dump_environment_object_summary(object, &mut out);
    }
    out
}

pub(super) fn dump_mop_environment_object(
    artifacts: &SessionArtifacts,
    object: &EnvironmentObject,
) -> String {
    if let Some(grammar_dump) = dump_grammar_mop_environment_object(artifacts, object) {
        return grammar_dump;
    }

    let mut out = String::new();
    let _ = writeln!(out, "mop object {}", object.id.as_str());
    let _ = writeln!(out, "kind: {}", object.kind.as_str());
    let _ = writeln!(out, "meta-class: {}", object.meta_class);
    let _ = writeln!(out, "origin: {}", object.origin.as_str());
    let _ = writeln!(out, "storage: {}", object.storage.as_str());
    let _ = writeln!(out, "source {}", render_source_facet(&object.source));
    let _ = writeln!(
        out,
        "documentation {}",
        render_documentation_facet(&object.documentation)
    );
    let _ = writeln!(
        out,
        "artifacts {}",
        render_artifact_facet(&object.artifacts)
    );
    let _ = writeln!(out, "inspection: {}", object.inspection.detail);
    out
}

pub(super) fn dump_environment_object_record(object: &EnvironmentObject) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "object {}", object.id);
    let _ = writeln!(out, "kind: {}", object.kind.as_str());
    let _ = writeln!(out, "class: {}", object.meta_class);
    let _ = writeln!(out, "origin: {}", object.origin.as_str());
    let _ = writeln!(out, "storage: {}", object.storage.as_str());
    let _ = writeln!(out, "presentation:");
    let _ = writeln!(out, "  title: {}", object.presentation.title);
    let _ = writeln!(out, "source:");
    let _ = writeln!(out, "  {}", render_source_facet(&object.source));
    let _ = writeln!(out, "documentation:");
    let _ = writeln!(
        out,
        "  {}",
        render_documentation_facet(&object.documentation)
    );
    let _ = writeln!(out, "artifacts:");
    if object.artifacts.keys.is_empty() {
        let _ = writeln!(out, "  <none>");
    } else {
        for key in &object.artifacts.keys {
            let _ = writeln!(out, "  {key}");
        }
    }
    let _ = writeln!(out, "affordances:");
    for affordance in &object.affordances.names {
        let _ = writeln!(out, "  {}", affordance.as_str());
    }
    let _ = writeln!(out, "execution:");
    if let Some(execution) = &object.execution {
        let _ = writeln!(out, "  {}", execution.detail);
    } else {
        let _ = writeln!(out, "  <none>");
    }
    let _ = writeln!(out, "inspection:");
    let _ = writeln!(out, "  {}", object.inspection.detail);
    if let Some(facet) = &object.typing {
        let _ = writeln!(out, "typing:");
        match facet {
            TypingFacet::Config { config, status } => {
                let _ = writeln!(
                    out,
                    "  config={} status={} {}",
                    typing::config_label(*config),
                    status.as_str(),
                    typing_policy_label(*config)
                );
            }
            TypingFacet::Decision {
                decision,
                severity,
                reasons,
                depends_on: _,
                assumes,
                codegen,
            } => {
                let _ = writeln!(
                    out,
                    "  check={} verdict={} rule={} severity={} codegen={}",
                    decision.check.as_str(),
                    decision.verdict.as_str(),
                    decision.rule.as_str(),
                    severity.as_str(),
                    codegen.as_str()
                );
                for (index, reason) in reasons.iter().enumerate() {
                    let _ = writeln!(out, "  because #{index}: {reason}");
                }
                for assumption in assumes {
                    let _ = writeln!(out, "  assumes: {assumption}");
                }
            }
            TypingFacet::SealedClass { assumption, .. } => {
                let _ = writeln!(out, "  closed-world: {assumption}");
            }
            TypingFacet::Finding {
                decision,
                strict,
                violation,
                fixes,
            } => {
                let _ = writeln!(
                    out,
                    "  decision={decision} strict={} violation={}",
                    strict.map_or("none", typing::StrictSource::as_str),
                    violation.map_or("none", typing::StrictViolation::as_str)
                );
                for (index, offer) in fixes.iter().enumerate() {
                    let _ = write!(
                        out,
                        "  fix #{index} {}: {}",
                        offer.fix.kind(),
                        offer.description
                    );
                    if let Some((target, type_source)) = &offer.annotation {
                        let _ = write!(out, " (annotate {target} {type_source})");
                    }
                    out.push('\n');
                }
            }
            TypingFacet::Contract { definition, .. } => {
                let _ = writeln!(out, "  contract of {definition}");
            }
            TypingFacet::Claims {
                definition,
                tally,
                strict_unmet,
            } => {
                let _ = writeln!(
                    out,
                    "  claims of {definition} sites={} relied={} runtime={} strict-unmet={strict_unmet}",
                    tally.sites, tally.relied, tally.runtime
                );
            }
            TypingFacet::Annotation {
                target,
                role,
                declaration,
                annotation,
            } => {
                let _ = writeln!(
                    out,
                    "  target={target} role={} declared={} annotation={}",
                    role.as_str(),
                    declaration.as_str(),
                    annotation.as_deref().unwrap_or("none")
                );
            }
        }
    }
    out
}

pub(super) fn dump_environment_object_summary(object: &EnvironmentObject, out: &mut String) {
    let _ = writeln!(out, "kind: {}", object.kind.as_str());
    let _ = writeln!(out, "title: {}", object.presentation.title);
    let _ = writeln!(out, "source {}", render_source_facet(&object.source));
    let _ = writeln!(
        out,
        "documentation {}",
        render_documentation_facet(&object.documentation)
    );
    let _ = writeln!(out, "inspection: {}", object.inspection.detail);
}

pub(super) fn lowered_function_for_object<'a>(
    lowered: &'a lower::Module,
    object: &EnvironmentObject,
) -> Option<&'a lower::Function> {
    let kind = match object.kind {
        EnvironmentKind::Function => lower::FunctionKind::Function(sem::FunctionId(object_index(
            object.id.as_str(),
            "function:f",
        )?
            as u32)),
        EnvironmentKind::Method => lower::FunctionKind::Method(sem::MethodId(object_index(
            object.id.as_str(),
            "method:m",
        )? as u32)),
        EnvironmentKind::Generic => lower::FunctionKind::Dispatcher(sem::GenericFunctionId(
            object_index(object.id.as_str(), "generic:g")? as u32,
        )),
        _ => return None,
    };
    lowered
        .functions
        .iter()
        .find(|function| function.kind == kind)
}

pub(super) fn lowered_function_kind_label(kind: lower::FunctionKind) -> String {
    match kind {
        lower::FunctionKind::Function(id) => format!("function:f{}", id.0),
        lower::FunctionKind::Method(id) => format!("method:m{}", id.0),
        lower::FunctionKind::Dispatcher(id) => format!("dispatcher generic:g{}", id.0),
        lower::FunctionKind::CallableThunk { callable } => {
            format!("callable-thunk {callable:?}")
        }
        lower::FunctionKind::Closure(id) => format!("closure:{}", id.0),
        lower::FunctionKind::ExitThunk { signature } => format!("exit-thunk sig{}", signature.0),
        lower::FunctionKind::BoxedEntry { typed } => format!("boxed-entry l{}", typed.0),
        lower::FunctionKind::CallableParts => String::from("callable-parts"),
        lower::FunctionKind::ConstantInitializer(id) => format!("constant-initializer:k{}", id.0),
        lower::FunctionKind::SlotDefault { class, slot } => {
            format!("slot-default c{}.s{}", class.0, slot.0)
        }
        lower::FunctionKind::Adapter { signature } => format!("adapter sig{}", signature.0),
    }
}

pub(super) fn dump_stage_name(stage: DumpStage) -> &'static str {
    match stage {
        DumpStage::Syntax => "syntax",
        DumpStage::Ast => "ast",
        DumpStage::Sem => "sem",
        DumpStage::Mop => "mop",
        DumpStage::Eop => "eop",
        DumpStage::Lowered => "lowered",
        DumpStage::Tape => "tape",
        DumpStage::Typing => "typing",
        DumpStage::Types => "types",
        DumpStage::All => "all",
    }
}

pub(super) fn render_affordances(affordances: &AffordanceFacet) -> String {
    let mut out = String::new();
    for (index, affordance) in affordances.names.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(affordance.as_str());
    }
    out
}

/// Hash domain of [`SessionArtifacts::claims_basis`].
pub(super) const CLAIMS_BASIS_DOMAIN: u64 = 0x636c_6169_6d73;

/// Stable EOP id of the session typing configuration object.
pub(super) const TYPING_CONFIG_OBJECT_ID: &str = "typing-config:session";

pub(super) fn value_class_label(module: &sem::Module, label: &str, class: sem::ClassId) -> String {
    module.classes.get(class.0 as usize).map_or_else(
        || format!("{label}(class#{})", class.0),
        |class| format!("{label}({})", class.name),
    )
}

pub(super) fn sem_kind_label(module: &sem::Module, kind: sem::ValueKind) -> String {
    match kind {
        sem::ValueKind::Any => "object-top".into(),
        sem::ValueKind::Union(union) => module.union_type_object(union).map_or_else(
            || "object-top".into(),
            |union| union.display(module).to_string(),
        ),
        sem::ValueKind::I64 => "integer".into(),
        sem::ValueKind::F64 => "float".into(),
        sem::ValueKind::I32 => "i32".into(),
        sem::ValueKind::U32 => "u32".into(),
        sem::ValueKind::F32 => "single-float".into(),
        sem::ValueKind::Bool => "boolean".into(),
        sem::ValueKind::Char => "character".into(),
        sem::ValueKind::Position => "string-position".into(),
        sem::ValueKind::Callable => "callable".into(),
        sem::ValueKind::String(class) => value_class_label(module, "string", class),
        sem::ValueKind::Symbol(class) => value_class_label(module, "symbol", class),
        sem::ValueKind::Vector(class) => value_class_label(module, "vector", class),
        sem::ValueKind::Object(class) => module.classes.get(class.0 as usize).map_or_else(
            || format!("class#{}", class.0),
            |class| format!("object({})", class.name),
        ),
        sem::ValueKind::ClassObject(class) => module.classes.get(class.0 as usize).map_or_else(
            || format!("class-object#{}", class.0),
            |class| format!("class-object({})", class.name),
        ),
        sem::ValueKind::GenericFunctionObject(generic) => {
            module.generics.get(generic.0 as usize).map_or_else(
                || format!("generic-function-object#{}", generic.0),
                |generic| format!("generic-function-object({})", generic.name),
            )
        }
        sem::ValueKind::MethodObject(method) => format!("method-object(m{})", method.0),
        sem::ValueKind::SlotDescriptorObject { class, slot } => {
            format!("slot-descriptor(c{}.s{})", class.0, slot.0)
        }
        sem::ValueKind::KnownCallable(callable) => {
            format!("known-callable({})", sem_callable_label(module, callable))
        }
        sem::ValueKind::Error => "error".into(),
    }
}

pub(super) fn sem_kind_list_label(module: &sem::Module, kinds: &[sem::ValueKind]) -> String {
    match kinds {
        [] => "()".into(),
        [kind] => sem_kind_label(module, *kind),
        _ => {
            let labels = kinds
                .iter()
                .map(|kind| sem_kind_label(module, *kind))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({labels})")
        }
    }
}

pub(super) fn runtime_kind_label(module: &sem::Module, kind: runtime::ValueKind) -> String {
    match kind {
        runtime::ValueKind::Any => "object-top".into(),
        runtime::ValueKind::I64 => "integer".into(),
        runtime::ValueKind::F64 => "float".into(),
        runtime::ValueKind::I32 => "i32".into(),
        runtime::ValueKind::U32 => "u32".into(),
        runtime::ValueKind::F32 => "single-float".into(),
        runtime::ValueKind::Bool => "boolean".into(),
        runtime::ValueKind::Character => "character".into(),
        runtime::ValueKind::Position => "string-position".into(),
        runtime::ValueKind::String(class) => value_class_label(module, "string", class),
        runtime::ValueKind::Symbol(class) => value_class_label(module, "symbol", class),
        runtime::ValueKind::Vector(class) => value_class_label(module, "vector", class),
        runtime::ValueKind::Object(class) => module.classes.get(class.0 as usize).map_or_else(
            || format!("class#{}", class.0),
            |class| format!("object({})", class.name),
        ),
        runtime::ValueKind::ClassObject(class) => module.classes.get(class.0 as usize).map_or_else(
            || format!("class-object#{}", class.0),
            |class| format!("class-object({})", class.name),
        ),
        runtime::ValueKind::GenericFunctionObject(generic) => {
            module.generics.get(generic.0 as usize).map_or_else(
                || format!("generic-function-object#{}", generic.0),
                |generic| format!("generic-function-object({})", generic.name),
            )
        }
        runtime::ValueKind::MethodObject(method) => format!("method-object(m{})", method.0),
        runtime::ValueKind::SlotDescriptorObject { class, slot } => {
            format!("slot-descriptor(c{}.s{})", class.0, slot.0)
        }
        runtime::ValueKind::Callable => "callable".into(),
    }
}

pub(super) const fn numeric_kind_label(kind: sem::NumericKind) -> &'static str {
    match kind {
        sem::NumericKind::Integer => "integer",
        sem::NumericKind::Float => "float",
        sem::NumericKind::I32 => "i32",
        sem::NumericKind::U32 => "u32",
        sem::NumericKind::SingleFloat => "single-float",
    }
}

pub(super) fn sem_kind_label_for_expr(kind: sem::ValueKind) -> String {
    match kind {
        sem::ValueKind::Any | sem::ValueKind::Union(_) => "object-top".into(),
        sem::ValueKind::I64 => "integer".into(),
        sem::ValueKind::F64 => "float".into(),
        sem::ValueKind::I32 => "i32".into(),
        sem::ValueKind::U32 => "u32".into(),
        sem::ValueKind::F32 => "single-float".into(),
        sem::ValueKind::Bool => "boolean".into(),
        sem::ValueKind::Char => "character".into(),
        sem::ValueKind::Position => "string-position".into(),
        sem::ValueKind::Callable => "callable".into(),
        sem::ValueKind::String(class) => format!("string(c{})", class.0),
        sem::ValueKind::Symbol(class) => format!("symbol(c{})", class.0),
        sem::ValueKind::Vector(class) => format!("vector(c{})", class.0),
        sem::ValueKind::Object(class) => format!("object(c{})", class.0),
        sem::ValueKind::ClassObject(class) => format!("class-object(c{})", class.0),
        sem::ValueKind::GenericFunctionObject(generic) => {
            format!("generic-function-object(g{})", generic.0)
        }
        sem::ValueKind::MethodObject(method) => format!("method-object(m{})", method.0),
        sem::ValueKind::SlotDescriptorObject { class, slot } => {
            format!("slot-descriptor(c{}.s{})", class.0, slot.0)
        }
        sem::ValueKind::KnownCallable(callable) => {
            format!("known-callable({})", sem_callable_label_for_expr(callable))
        }
        sem::ValueKind::Error => "error".into(),
    }
}

pub(super) fn sem_kind_list_label_for_expr(kinds: &[sem::ValueKind]) -> String {
    match kinds {
        [] => "()".into(),
        [kind] => sem_kind_label_for_expr(*kind),
        values => {
            let values = values
                .iter()
                .map(|kind| sem_kind_label_for_expr(*kind))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({values})")
        }
    }
}

pub(super) fn sem_runtime_repr(kind: sem::ValueKind) -> &'static str {
    match kind {
        sem::ValueKind::Any | sem::ValueKind::Union(_) => "boxed-any",
        sem::ValueKind::I64 => "i64",
        sem::ValueKind::F64 => "f64",
        sem::ValueKind::I32 => "i32",
        sem::ValueKind::U32 => "u32",
        sem::ValueKind::F32 => "f32",
        sem::ValueKind::Bool => "bool",
        sem::ValueKind::Char => "character",
        sem::ValueKind::Position => "string-position",
        sem::ValueKind::String(_)
        | sem::ValueKind::Symbol(_)
        | sem::ValueKind::Vector(_)
        | sem::ValueKind::Object(_)
        | sem::ValueKind::ClassObject(_)
        | sem::ValueKind::GenericFunctionObject(_)
        | sem::ValueKind::MethodObject(_)
        | sem::ValueKind::SlotDescriptorObject { .. } => "object-handle",
        sem::ValueKind::Callable => "closure",
        sem::ValueKind::KnownCallable(_) => "compile-time-callable",
        sem::ValueKind::Error => "error",
    }
}

pub(super) fn runtime_repr(kind: runtime::ValueKind) -> &'static str {
    match kind {
        runtime::ValueKind::Any => "boxed-any",
        runtime::ValueKind::I64 => "i64",
        runtime::ValueKind::F64 => "f64",
        runtime::ValueKind::I32 => "i32",
        runtime::ValueKind::U32 => "u32",
        runtime::ValueKind::F32 => "f32",
        runtime::ValueKind::Bool => "bool",
        runtime::ValueKind::Character => "character",
        runtime::ValueKind::Position => "string-position",
        runtime::ValueKind::String(_)
        | runtime::ValueKind::Symbol(_)
        | runtime::ValueKind::Vector(_)
        | runtime::ValueKind::Object(_)
        | runtime::ValueKind::ClassObject(_)
        | runtime::ValueKind::GenericFunctionObject(_)
        | runtime::ValueKind::MethodObject(_)
        | runtime::ValueKind::SlotDescriptorObject { .. } => "object-handle",
        runtime::ValueKind::Callable => "closure",
    }
}

pub(super) fn sem_slot_init_value_label(slot: &sem::Slot) -> &'static str {
    if slot.init_value.is_some() {
        "yes"
    } else {
        "none"
    }
}

pub(super) fn sem_effective_slot_init_value_label(slot: &sem::EffectiveSlot) -> &'static str {
    if slot.init_value.is_some() {
        "yes"
    } else {
        "none"
    }
}

pub(super) fn sem_slot_allocation_label(allocation: sem::SlotAllocation) -> &'static str {
    match allocation {
        sem::SlotAllocation::Instance => "instance",
    }
}

pub(super) fn sem_slot_mutability_label(mutability: sem::SlotMutability) -> &'static str {
    match mutability {
        sem::SlotMutability::Mutable => "mutable",
        sem::SlotMutability::Constant => "constant",
    }
}

pub(super) fn sem_intrinsic_label(intrinsic: sem::Intrinsic) -> &'static str {
    match intrinsic {
        // The symbol, unlike the name, tells overloads apart.
        sem::Intrinsic::Text(function) => function.symbol(),
        sem::Intrinsic::StringStep => "string-step",
        sem::Intrinsic::CharCompare(op) => match op {
            sem::CompareOp::Eq => "character=",
            sem::CompareOp::Lt => "character<",
            sem::CompareOp::Le => "character<=",
            sem::CompareOp::Gt => "character>",
            sem::CompareOp::Ge => "character>=",
        },
        sem::Intrinsic::CharToInteger => "as(<integer>, <character>)",
        sem::Intrinsic::PositionCompare(op) => match op {
            sem::CompareOp::Eq => "position=",
            sem::CompareOp::Lt => "position<",
            sem::CompareOp::Le => "position<=",
            sem::CompareOp::Gt => "position>",
            sem::CompareOp::Ge => "position>=",
        },
        sem::Intrinsic::PositionToInteger => "byte-offset",
        sem::Intrinsic::IntegerDivision(function) => function.symbol(),
        sem::Intrinsic::ObjectClass => "object-class",
        sem::Intrinsic::ClassName => "class-name",
        sem::Intrinsic::ClassDirectSuperclass => "class-direct-superclass",
        sem::Intrinsic::ClassDirectSlots => "class-direct-slots",
        sem::Intrinsic::ClassEffectiveSlots => "class-effective-slots",
        sem::Intrinsic::SlotName => "slot-name",
        sem::Intrinsic::SlotType => "slot-type",
        sem::Intrinsic::SlotInitKeyword => "slot-init-keyword",
        sem::Intrinsic::SlotMutable => "slot-mutable?",
        sem::Intrinsic::SlotGetter => "slot-getter",
        sem::Intrinsic::SlotSetter => "slot-setter",
        sem::Intrinsic::GenericFunctionName => "generic-function-name",
        sem::Intrinsic::GenericFunctionMethods => "generic-function-methods",
        sem::Intrinsic::MethodGenericFunction => "method-generic-function",
        sem::Intrinsic::MethodSpecializers => "method-specializers",
        sem::Intrinsic::CollectionSize => "size",
        sem::Intrinsic::VectorElement | sem::Intrinsic::TableElement => "element",
        sem::Intrinsic::VectorElementOr | sem::Intrinsic::TableElementOr => "element-or",
        sem::Intrinsic::VectorElementSetter | sem::Intrinsic::TableElementSetter => {
            "element-setter"
        }
        sem::Intrinsic::StretchyAdd => "add!",
        sem::Intrinsic::TableKeyExists => "key-exists?",
        sem::Intrinsic::TableRemoveKey => "remove-key!",
        sem::Intrinsic::MakeVector => "make-vector",
        sem::Intrinsic::MakeStretchyVector => "make-stretchy-vector",
        sem::Intrinsic::MakeTable => "make-table",
        sem::Intrinsic::TableVersion => "table-version",
        sem::Intrinsic::TablePositions => "table-positions",
        sem::Intrinsic::TableNextPosition => "table-next-position",
        sem::Intrinsic::TablePositionValue => "table-position-value",
        sem::Intrinsic::TablePositionKey => "table-position-key",
        sem::Intrinsic::VectorConstant => "vector-constant?",
        sem::Intrinsic::ListPair => "pair",
        sem::Intrinsic::ListHead => "head",
        sem::Intrinsic::ListTail => "tail",
        sem::Intrinsic::ListHeadSetter => "head-setter",
        sem::Intrinsic::ListTailSetter => "tail-setter",
        sem::Intrinsic::EmptyList => "#()",
        sem::Intrinsic::Unsupplied => "$unsupplied",
        sem::Intrinsic::KeywordAbsent => "keyword-absent",
        sem::Intrinsic::FloatToString => "float-to-string",
        sem::Intrinsic::IntegerToString => "integer-to-string",
        sem::Intrinsic::Concatenate => "concatenate",
        sem::Intrinsic::InstanceOfType => "instance?",
        sem::Intrinsic::LimitedIntegerBase => "limited-integer-base",
        sem::Intrinsic::LimitedIntegerMin => "limited-integer-min",
        sem::Intrinsic::LimitedIntegerMax => "limited-integer-max",
        sem::Intrinsic::SubclassTypeClass => "subclass-type-class",
        sem::Intrinsic::TypeName => "type-name",
    }
}

pub(super) fn sem_callable_label(module: &sem::Module, callable: sem::KnownCallable) -> String {
    match callable {
        sem::KnownCallable::DirectFunction(function) => {
            module.functions.get(function.0 as usize).map_or_else(
                || format!("function#{}", function.0),
                |function| format!("function {}", function.name),
            )
        }
        sem::KnownCallable::GenericFunction(generic) => {
            module.generics.get(generic.0 as usize).map_or_else(
                || format!("generic#{}", generic.0),
                |generic| format!("generic {}", generic.name),
            )
        }
    }
}

pub(super) fn sem_callable_label_for_expr(callable: sem::KnownCallable) -> String {
    match callable {
        sem::KnownCallable::DirectFunction(function) => format!("function f{}", function.0),
        sem::KnownCallable::GenericFunction(generic) => format!("generic g{}", generic.0),
    }
}

pub(super) fn dump_sem_locals(
    module: &sem::Module,
    out: &mut String,
    locals: &[sem::Local],
    indent: usize,
) {
    for local in locals {
        indent_line(out, indent);
        let _ = writeln!(
            out,
            "local l{} {} {} {}{}",
            local.id.0,
            local.definition,
            local.name,
            sem_kind_label(module, local.kind),
            if local.shared { " shared" } else { "" }
        );
    }
}

pub(super) fn dump_sem_block(out: &mut String, block: &sem::Block, indent: usize) {
    for statement in &block.statements {
        indent_line(out, indent);
        match statement {
            sem::Statement::Let(binding) => {
                let _ = write!(out, "let ");
                dump_sem_local_list(out, &binding.locals);
                out.push('\n');
                dump_sem_expr(out, &binding.value, indent + 2);
            }
            sem::Statement::Expr(expr) => {
                let _ = writeln!(out, "effect");
                dump_sem_expr(out, expr, indent + 2);
            }
        }
    }
    indent_line(out, indent);
    let _ = writeln!(out, "result");
    dump_sem_expr(out, &block.result, indent + 2);
}

pub(super) fn dump_sem_local_list(out: &mut String, locals: &[sem::LocalId]) {
    match locals {
        [] => {
            let _ = write!(out, "()");
        }
        [local] => {
            let _ = write!(out, "l{}", local.0);
        }
        _ => {
            out.push('(');
            for (index, local) in locals.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "l{}", local.0);
            }
            out.push(')');
        }
    }
}

/// Renders ` site=sN` for a check site, or nothing for an operation that
/// cannot trap.
pub(super) fn optional_site_label(site: Option<sem::SiteId>) -> String {
    site.map_or_else(String::new, |site| format!(" site={site}"))
}

pub(super) fn dump_sem_expr(out: &mut String, expr: &sem::Expr, indent: usize) {
    indent_line(out, indent);
    match expr {
        sem::Expr::ConstI64 { value, .. } => {
            let _ = writeln!(out, "const.i64 {value}");
        }
        sem::Expr::ConstF64 { value, .. } => {
            let _ = writeln!(out, "const.f64 {value}");
        }
        sem::Expr::Const32 { value, .. } => {
            let _ = writeln!(out, "const.32 {value}");
        }
        sem::Expr::ConstBool { value, .. } => {
            let _ = writeln!(out, "const.bool {value}");
        }
        sem::Expr::ConstChar { value, .. } => {
            let _ = writeln!(out, "const.char {value:?}");
        }
        sem::Expr::StringLiteral { value, class, .. } => {
            let _ = writeln!(out, "literal.string {:?} class=c{}", value, class.0);
        }
        sem::Expr::SymbolLiteral { name, class, .. } => {
            let _ = writeln!(out, "literal.symbol #{name} class=c{}", class.0);
        }
        sem::Expr::VectorLiteral {
            elements, class, ..
        } => {
            let _ = writeln!(
                out,
                "literal.vector class=c{} elements={}",
                class.0,
                elements.len()
            );
            for element in elements {
                dump_sem_expr(out, element, indent + 2);
            }
        }
        sem::Expr::Values {
            values,
            result_kinds,
            ..
        } => {
            let _ = writeln!(out, "values results={result_kinds:?}");
            for value in values {
                dump_sem_expr(out, value, indent + 2);
            }
        }
        sem::Expr::Local {
            local, result_kind, ..
        } => {
            let _ = writeln!(
                out,
                "local l{} as {}",
                local.0,
                sem_kind_label_for_expr(*result_kind)
            );
        }
        sem::Expr::Capture {
            capture,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "capture c{} as {}",
                capture.0,
                sem_kind_label_for_expr(*result_kind)
            );
        }
        sem::Expr::ConstantRef {
            constant,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "constant-ref k{} as {}",
                constant.0,
                sem_kind_label_for_expr(*result_kind)
            );
        }
        sem::Expr::SlotDefault {
            class,
            slot,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "slot-default c{}.s{} as {}",
                class.0,
                slot.0,
                sem_kind_label_for_expr(*result_kind)
            );
        }
        sem::Expr::ClassObject { class, .. } => {
            let _ = writeln!(out, "class-object c{}", class.0);
        }
        sem::Expr::TypeObject { object, .. } => {
            let _ = writeln!(out, "type-object {object:?}");
        }
        sem::Expr::KnownCallable { callable, .. } => {
            let _ = writeln!(
                out,
                "known-callable {}",
                sem_callable_label_for_expr(*callable)
            );
        }
        sem::Expr::Closure {
            closure,
            captures,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "closure c{} captures={} result={}",
                closure.0,
                captures.len(),
                sem_kind_label_for_expr(*result_kind)
            );
        }
        sem::Expr::GenericFunctionObject { generic, .. } => {
            let _ = writeln!(out, "generic-function-object g{}", generic.0);
        }
        sem::Expr::IntrinsicCall {
            intrinsic,
            args,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "intrinsic {} result={}",
                sem_intrinsic_label(*intrinsic),
                sem_kind_label_for_expr(*result_kind)
            );
            for arg in args {
                dump_sem_expr(out, arg, indent + 2);
            }
        }
        sem::Expr::HostCall {
            function,
            args,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "host-call h{} result={}",
                function.0,
                sem_kind_label_for_expr(*result_kind)
            );
            for arg in args {
                dump_sem_expr(out, arg, indent + 2);
            }
        }
        sem::Expr::DirectCall { function, args, .. } => {
            let _ = writeln!(out, "direct-call f{}", function.0);
            for arg in args {
                dump_sem_expr(out, arg, indent + 2);
            }
        }
        sem::Expr::CallableCall {
            callable,
            args,
            arguments,
            result_kinds,
            ..
        } => {
            let _ = writeln!(
                out,
                "callable-call result={}{}",
                sem_kind_list_label_for_expr(result_kinds),
                call_arguments_label(*arguments)
            );
            dump_sem_expr(out, callable, indent + 2);
            for arg in args {
                dump_sem_expr(out, arg, indent + 2);
            }
        }
        sem::Expr::GenericCall {
            generic,
            args,
            site,
            ..
        } => {
            let _ = writeln!(out, "generic-call g{} site={site}", generic.0);
            for arg in args {
                dump_sem_expr(out, arg, indent + 2);
            }
        }
        sem::Expr::Signal {
            condition,
            condition_class,
            result_kinds,
            ..
        } => {
            let _ = writeln!(
                out,
                "signal c{} result={}",
                condition_class.0,
                sem_kind_list_label_for_expr(result_kinds)
            );
            dump_sem_expr(out, condition, indent + 2);
        }
        sem::Expr::ClassOf { object, class, .. } => {
            let _ = writeln!(out, "class-of c{}", class.0);
            dump_sem_expr(out, object, indent + 2);
        }
        sem::Expr::InstanceOf {
            value, class, site, ..
        } => {
            let _ = writeln!(out, "instance? c{} site={site}", class.0);
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::InstanceOfLimited {
            value, range, site, ..
        } => {
            let _ = writeln!(out, "instance? {} site={site}", range_test_name(*range));
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::Cast {
            value, class, site, ..
        } => {
            let _ = writeln!(out, "as c{} site={site}", class.0);
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::CheckUnion {
            value, union, site, ..
        } => {
            let _ = writeln!(out, "check union#{} site={site}", union.0);
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::MakeObject {
            class,
            class_id,
            init_args,
            fields,
            ..
        } => {
            let _ = writeln!(out, "make c{}", class_id.0);
            indent_line(out, indent + 2);
            let _ = writeln!(out, "class");
            dump_sem_expr(out, class, indent + 4);
            if !init_args.is_empty() {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "init-args");
                for arg in init_args {
                    indent_line(out, indent + 4);
                    let _ = writeln!(out, "{}: -> s{}", arg.keyword, arg.slot.0);
                    dump_sem_expr(out, &arg.value, indent + 6);
                }
            }
            for field in fields {
                indent_line(out, indent + 2);
                let _ = writeln!(
                    out,
                    "field s{} source={}",
                    field.slot.0,
                    sem_field_init_source_label(field.source)
                );
                dump_sem_expr(out, &field.value, indent + 4);
            }
        }
        sem::Expr::MakeRuntimeClass {
            class,
            bound,
            init_args,
            candidates,
            ..
        } => {
            let _ = writeln!(out, "make-runtime-class bound=c{}", bound.0);
            indent_line(out, indent + 2);
            let _ = writeln!(out, "class");
            dump_sem_expr(out, class, indent + 4);
            if !init_args.is_empty() {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "init-args");
                for arg in init_args {
                    indent_line(out, indent + 4);
                    let _ = writeln!(out, "{}: -> s{}", arg.keyword, arg.slot.0);
                    dump_sem_expr(out, &arg.value, indent + 6);
                }
            }
            for candidate in candidates {
                indent_line(out, indent + 2);
                match &candidate.missing_keyword {
                    Some(keyword) => {
                        let _ = writeln!(out, "candidate c{} missing={keyword}", candidate.class.0);
                    }
                    None => {
                        let _ = writeln!(out, "candidate c{}", candidate.class.0);
                    }
                }
                for field in &candidate.defaults {
                    indent_line(out, indent + 4);
                    let _ = writeln!(
                        out,
                        "field s{} source={}",
                        field.slot.0,
                        sem_field_init_source_label(field.source)
                    );
                    dump_sem_expr(out, &field.value, indent + 6);
                }
            }
        }
        sem::Expr::AccessorCall {
            accessor,
            receiver,
            class,
            slot,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "accessor-call {accessor} c{}.s{} result={result_kind:?}",
                class.0, slot.0
            );
            dump_sem_expr(out, receiver, indent + 2);
        }
        sem::Expr::SlotWrite {
            setter,
            receiver,
            value,
            class,
            slot,
            result_kind,
            ..
        } => {
            let _ = writeln!(
                out,
                "slot-write {setter} c{}.s{} result={result_kind:?}",
                class.0, slot.0
            );
            dump_sem_expr(out, receiver, indent + 2);
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::AssignLocal {
            local,
            result_kind,
            value,
            ..
        } => {
            let _ = writeln!(out, "assign l{} result={result_kind:?}", local.0);
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::AssignCapture {
            capture,
            result_kind,
            value,
            ..
        } => {
            let _ = writeln!(out, "assign-capture k{} result={result_kind:?}", capture.0);
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::Loop {
            kind, test, body, ..
        } => {
            let _ = writeln!(out, "loop {}", sem_loop_label(*kind));
            dump_sem_expr(out, test, indent + 2);
            indent_line(out, indent + 2);
            let _ = writeln!(out, "body");
            dump_sem_block(out, body, indent + 4);
        }
        sem::Expr::Binary {
            op,
            kind,
            lhs,
            rhs,
            site,
            ..
        } => {
            let _ = writeln!(
                out,
                "binary {op:?} {}{}",
                numeric_kind_label(*kind),
                optional_site_label(*site)
            );
            dump_sem_expr(out, lhs, indent + 2);
            dump_sem_expr(out, rhs, indent + 2);
        }
        sem::Expr::Negate {
            kind, value, site, ..
        } => {
            let _ = writeln!(
                out,
                "negate {}{}",
                numeric_kind_label(*kind),
                optional_site_label(*site)
            );
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::Convert {
            to, value, site, ..
        } => {
            let _ = writeln!(out, "convert to {} site={site}", numeric_kind_label(*to));
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::CheckRange {
            value, range, site, ..
        } => {
            let _ = writeln!(out, "check {} site={site}", sem::limited_type_name(*range));
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::FloatCall { builtin, args, .. } => {
            let _ = writeln!(out, "float-call {}", builtin.name());
            for arg in args {
                dump_sem_expr(out, arg, indent + 2);
            }
        }
        sem::Expr::Compare {
            op, kind, lhs, rhs, ..
        } => {
            let _ = writeln!(out, "compare {op:?} {}", numeric_kind_label(*kind));
            dump_sem_expr(out, lhs, indent + 2);
            dump_sem_expr(out, rhs, indent + 2);
        }
        sem::Expr::MixedCompare {
            op,
            lhs_kind,
            lhs,
            rhs,
            ..
        } => {
            let _ = writeln!(
                out,
                "exact-compare {op:?} {}",
                numeric_kind_label(*lhs_kind)
            );
            dump_sem_expr(out, lhs, indent + 2);
            dump_sem_expr(out, rhs, indent + 2);
        }
        sem::Expr::ValueEqual { lhs, rhs, kind, .. } => {
            let _ = writeln!(out, "value-eq {}", sem_kind_label_for_expr(*kind));
            dump_sem_expr(out, lhs, indent + 2);
            dump_sem_expr(out, rhs, indent + 2);
        }
        sem::Expr::Identical { lhs, rhs, .. } => {
            let _ = writeln!(out, "identical");
            dump_sem_expr(out, lhs, indent + 2);
            dump_sem_expr(out, rhs, indent + 2);
        }
        sem::Expr::If {
            condition,
            refinement,
            then_branch,
            else_branch,
            ..
        } => {
            let _ = writeln!(out, "if");
            indent_line(out, indent + 2);
            let _ = writeln!(out, "condition");
            dump_sem_expr(out, condition, indent + 4);
            if let Some(refinement) = refinement {
                indent_line(out, indent + 2);
                let _ = writeln!(
                    out,
                    "refinement l{} => {}",
                    refinement.local.0,
                    sem_kind_label_for_expr(refinement.kind)
                );
            }
            indent_line(out, indent + 2);
            let _ = writeln!(out, "then");
            dump_sem_expr(out, then_branch, indent + 4);
            indent_line(out, indent + 2);
            let _ = writeln!(out, "else");
            dump_sem_expr(out, else_branch, indent + 4);
        }
        sem::Expr::Discard { value, .. } => {
            let _ = writeln!(out, "discard");
            dump_sem_expr(out, value, indent + 2);
        }
        sem::Expr::Handle { body, restart, .. } => {
            let condition = restart
                .condition_local
                .map_or(String::from("none"), |local| format!("l{}", local.0));
            let _ = writeln!(
                out,
                "handle restart c{} condition={condition} result={}",
                restart.specializer.0,
                sem_kind_list_label_for_expr(&restart.result_kinds)
            );
            if let Some(guard) = &restart.guard {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "guard");
                dump_sem_expr(out, guard, indent + 4);
            }
            indent_line(out, indent + 2);
            let _ = writeln!(out, "body");
            dump_sem_expr(out, body, indent + 4);
            indent_line(out, indent + 2);
            let _ = writeln!(out, "restart");
            dump_sem_expr(out, &restart.body, indent + 4);
        }
        sem::Expr::Block {
            exit,
            body,
            cleanup,
            ..
        } => {
            let _ = write!(out, "block-expr cleanup={}", cleanup.is_some());
            if let Some(exit) = exit {
                let _ = write!(
                    out,
                    " exit=l{} result={}",
                    exit.local.0,
                    sem_kind_list_label_for_expr(&exit.result_kinds)
                );
            }
            out.push('\n');
            indent_line(out, indent + 2);
            let _ = writeln!(out, "body");
            dump_sem_block(out, body, indent + 4);
            if let Some(cleanup) = cleanup {
                indent_line(out, indent + 2);
                let _ = writeln!(out, "cleanup");
                dump_sem_block(out, cleanup, indent + 4);
            }
        }
        sem::Expr::Error { .. } => {
            let _ = writeln!(out, "error");
        }
    }
}

pub(super) fn sem_class_origin_label(origin: sem::ClassOrigin) -> String {
    match origin {
        sem::ClassOrigin::ObjectRoot => "object-root".into(),
        sem::ClassOrigin::Native => "native".into(),
        sem::ClassOrigin::BuiltinValue { kind } => format!("builtin-value({})", kind.name()),
        sem::ClassOrigin::Condition { class } => format!("kernel-condition({})", class.name()),
        sem::ClassOrigin::HostBacked { host_class } => {
            format!("host-backed(hc{})", host_class.0)
        }
    }
}

pub(super) fn sem_generic_origin_label(origin: sem::GenericFunctionOrigin) -> String {
    match origin {
        sem::GenericFunctionOrigin::Source => "source".into(),
        sem::GenericFunctionOrigin::SlotSetter { class, slot } => {
            format!("slot-setter(c{}.s{})", class.0, slot.0)
        }
        sem::GenericFunctionOrigin::Numeric { operator } => {
            format!("numeric({}) sealed=<real>", operator.name())
        }
        sem::GenericFunctionOrigin::Collection { function } => {
            format!("collection({})", function.name())
        }
        sem::GenericFunctionOrigin::BuiltIn { .. } => "built-in".into(),
        sem::GenericFunctionOrigin::SlotGetter { .. } => "slot-getter".into(),
    }
}

pub(super) fn sem_method_origin_label(origin: sem::MethodOrigin) -> String {
    match origin {
        sem::MethodOrigin::Source => "source".into(),
        sem::MethodOrigin::SlotSetter { class, slot } => {
            format!("slot-setter(c{}.s{})", class.0, slot.0)
        }
        sem::MethodOrigin::Session { sequence } => format!("session(#{sequence})"),
        sem::MethodOrigin::Numeric { operator } => format!("numeric({})", operator.name()),
        sem::MethodOrigin::Collection { function } => format!("collection({})", function.name()),
        sem::MethodOrigin::BuiltIn => "built-in".into(),
        sem::MethodOrigin::SlotGetter { class, slot } => {
            format!("slot-getter(c{}.s{})", class.0, slot.0)
        }
    }
}

pub(super) fn sem_superclass_label(
    module: &sem::Module,
    superclass: Option<sem::ClassId>,
) -> String {
    superclass.map_or_else(
        || "<none>".into(),
        |class| {
            module.classes.get(class.0 as usize).map_or_else(
                || format!("c{}:<missing>", class.0),
                |class| format!("c{}:{}", class.id.0, class.name),
            )
        },
    )
}

pub(super) fn sem_superclass_chain_label(module: &sem::Module, class: sem::ClassId) -> String {
    let mut parts = Vec::new();
    for class_id in module.superclass_chain(class) {
        parts.push(module.classes.get(class_id.0 as usize).map_or_else(
            || format!("c{}:<missing>", class_id.0),
            |class| format!("c{}:{}", class.id.0, class.name),
        ));
    }
    parts.join(" -> ")
}

pub(super) fn sem_effective_slot_source_label(
    class: &sem::Class,
    slot: &sem::EffectiveSlot,
) -> String {
    let source = if slot.source_class == class.id {
        "direct"
    } else {
        "inherited"
    };
    format!(
        "source={source} source-slot=c{}.s{}",
        slot.source_class.0, slot.source_slot.0
    )
}

pub(super) fn sem_initialization_plan_summary(module: &sem::Module, class: &sem::Class) -> String {
    let steps = class
        .initialization_plan
        .steps
        .iter()
        .map(|step| sem_initialization_step_summary(module, step))
        .collect::<Vec<_>>();
    format!("[{}]", steps.join(","))
}

pub(super) fn sem_initialization_keywords(class: &sem::Class) -> String {
    let keywords = class
        .initialization_plan
        .steps
        .iter()
        .map(|step| format!("{}:", step.init_keyword))
        .collect::<Vec<_>>();
    format!("[{}]", keywords.join(","))
}

pub(super) fn sem_initialization_step_summary(
    module: &sem::Module,
    step: &sem::InitializationStep,
) -> String {
    format!(
        "s{}:{}:{}:{}:default={}:{}",
        step.slot.0,
        step.init_keyword,
        sem_initialization_source_label(step),
        sem_initialization_required_label(step),
        yes_no(step.has_default),
        sem_kind_label(module, step.kind)
    )
}

pub(super) fn sem_initialization_step_detail(
    module: &sem::Module,
    class: &sem::Class,
    step: &sem::InitializationStep,
) -> String {
    let slot_name = class
        .effective_slots
        .get(step.slot.0 as usize)
        .map_or("<missing>", |slot| slot.name.as_str());
    format!(
        "slot={slot_name} keyword={}: source={} c{}.s{} kind={} type={} required={} default={} override=explicit-init-arg",
        step.init_keyword,
        sem_initialization_source_label(step),
        step.source_class.0,
        step.source_slot.0,
        sem_kind_label(module, step.kind),
        step.type_name,
        yes_no(step.required_init_keyword),
        yes_no(step.has_default)
    )
}

pub(super) fn sem_initialization_source_label(step: &sem::InitializationStep) -> &'static str {
    if step.inherited {
        "inherited"
    } else {
        "direct"
    }
}

pub(super) fn sem_initialization_required_label(step: &sem::InitializationStep) -> &'static str {
    if step.required_init_keyword {
        "required"
    } else {
        "optional"
    }
}

pub(super) fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

pub(super) fn dispatch_params_label(params: &[usize]) -> String {
    format!(
        "({})",
        params
            .iter()
            .map(|index| (index + 1).to_string())
            .collect::<Vec<_>>()
            .join(",")
    )
}

pub(super) fn sem_kind_vector_label(module: &sem::Module, kinds: &[sem::ValueKind]) -> String {
    format!(
        "({})",
        kinds
            .iter()
            .copied()
            .map(|kind| sem_kind_label(module, kind))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub(super) fn exact_class_vector_label(
    module: &sem::Module,
    classes: &[Option<sem::ClassId>],
) -> String {
    format!(
        "({})",
        classes
            .iter()
            .copied()
            .map(|class| class.map_or_else(|| "unknown".into(), |class| class_label(module, class)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub(super) fn distance_vector_label(distances: &[Option<usize>]) -> String {
    if distances.is_empty() {
        return "unknown".into();
    }
    format!(
        "({})",
        distances
            .iter()
            .map(|distance| distance
                .map_or_else(|| "unknown".into(), |distance| distance.to_string()))
            .collect::<Vec<_>>()
            .join(",")
    )
}

pub(super) fn sem_dispatch_applicability_label(
    module: &sem::Module,
    specializer: sem::ClassId,
) -> String {
    let applicable = module
        .classes
        .iter()
        .filter_map(|class| {
            module
                .inheritance_distance(class.id, specializer)
                .map(|distance| format!("c{}:{}@{distance}", class.id.0, class.name))
        })
        .collect::<Vec<_>>();
    format!("[{}]", applicable.join(","))
}

pub(super) fn sem_specializer_label(
    module: &sem::Module,
    specializer: sem::MethodSpecializer,
) -> String {
    specializer.map_or_else(|| "<object>".into(), |class| class_label(module, class))
}

pub(super) fn sem_specializer_vector_label(
    module: &sem::Module,
    specializers: &[sem::MethodSpecializer],
) -> String {
    format!(
        "({})",
        specializers
            .iter()
            .copied()
            .map(|specializer| sem_specializer_label(module, specializer))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub(super) fn sem_specializer_origin_vector_label(
    module: &sem::Module,
    specializers: &[sem::MethodSpecializer],
) -> String {
    format!(
        "({})",
        specializers
            .iter()
            .copied()
            .map(|specializer| {
                specializer.map_or_else(
                    || "top".into(),
                    |class| {
                        module.classes.get(class.0 as usize).map_or_else(
                            || "missing".into(),
                            |class| sem_class_origin_label(class.origin),
                        )
                    },
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub(super) fn sem_dispatch_applicability_vector_label(
    module: &sem::Module,
    specializers: &[sem::MethodSpecializer],
) -> String {
    format!(
        "({})",
        specializers
            .iter()
            .copied()
            .map(|specializer| {
                specializer.map_or_else(
                    || "[<object>]".into(),
                    |class| sem_dispatch_applicability_label(module, class),
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub(super) fn sem_slot_origin_label(origin: sem::SlotOrigin) -> String {
    match origin {
        sem::SlotOrigin::Native => "native".into(),
        sem::SlotOrigin::HostBacked {
            host_class,
            host_slot,
        } => format!("host-backed(hc{}.hs{})", host_class.0, host_slot.0),
    }
}

pub(super) fn artifact_label(artifact: QueryArtifact) -> String {
    artifact.label()
}

pub(super) fn sem_field_init_source_label(source: sem::FieldInitSource) -> &'static str {
    match source {
        sem::FieldInitSource::Explicit => "explicit",
        sem::FieldInitSource::Default => "default",
    }
}

pub(super) fn indent_line(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
}

/// How a dump marks a callable call whose arguments are not one for each
/// parameter: ` rest` when the call made a `#rest` vector, ` spread` for
/// `apply`'s.
pub(super) const fn call_arguments_label(arguments: sem::CallArguments) -> &'static str {
    match arguments {
        sem::CallArguments::Each => "",
        sem::CallArguments::Rest => " rest",
        sem::CallArguments::Spread => " spread",
    }
}

impl SessionArtifacts {
    /// Dumps one stage as text.
    #[must_use]
    pub fn dump_stage(&self, stage: DumpStage) -> String {
        match stage {
            DumpStage::Syntax => dump_syntax(&self.syntax),
            DumpStage::Ast => dump_ast(&self.ast),
            DumpStage::Sem => dump_sem(&self.sem),
            DumpStage::Mop => dump_mop(self),
            DumpStage::Eop => dump_eop(self),
            DumpStage::Lowered => self.lowered.as_ref().map_or_else(
                || format!("lowered unavailable: {:?}\n", self.lower_error),
                lower::Module::dump,
            ),
            DumpStage::Tape => self.tape.as_ref().map_or_else(
                || format!("tape unavailable: {:?}\n", self.tape_error),
                |tape| {
                    format!(
                        "{}",
                        execution_tape::disasm::disassemble_verified(tape.program())
                    )
                },
            ),
            DumpStage::Typing => self.typing.dump(&self.sem),
            DumpStage::Types => {
                let sites = self.annotation_sites();
                self.typing
                    .dump_types_with(&self.sem, &|anchor| annotation_label(&sites, anchor))
            }
            DumpStage::All => {
                let mut out = String::new();
                for stage in [
                    DumpStage::Syntax,
                    DumpStage::Ast,
                    DumpStage::Sem,
                    DumpStage::Mop,
                    DumpStage::Eop,
                    DumpStage::Lowered,
                    DumpStage::Tape,
                    DumpStage::Typing,
                    DumpStage::Types,
                ] {
                    let _ = writeln!(out, "== {stage:?} ==");
                    out.push_str(&self.dump_stage(stage));
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push('\n');
                }
                out
            }
        }
    }

    /// Dumps one stage for a single projected environment object.
    ///
    /// This is the object-scoped counterpart to [`Self::dump_stage`]. Whole
    /// stage dumps remain available through [`Self::dump_stage`]; this method
    /// keeps workbench tools from slicing broad text dumps when the user has
    /// already selected an environment object.
    #[must_use]
    pub fn dump_environment_object_stage(
        &self,
        object_id: &str,
        stage: DumpStage,
    ) -> Option<String> {
        let object = self
            .environment_objects()
            .into_iter()
            .find(|object| object.id.as_str() == object_id)?;
        if object.kind == EnvironmentKind::SourceFile {
            return Some(self.dump_stage(stage));
        }
        Some(dump_environment_object_stage(self, &object, stage))
    }

    /// Dumps the MOP dispatch-table section.
    #[must_use]
    pub fn dump_mop_dispatch_table(&self) -> String {
        dump_mop_dispatch_table(&self.sem)
    }

    /// Dumps the MOP runtime-layout section.
    #[must_use]
    pub fn dump_mop_runtime_layout(&self) -> String {
        dump_mop_runtime_layout(self)
    }

    /// Dumps stable artifact keys and dependencies.
    #[must_use]
    pub fn dump_artifact_graph(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "artifact graph for {} ({})",
            self.source.name, self.source.id
        );
        let _ = writeln!(out, "artifacts:");
        for report in self.artifact_metrics() {
            let _ = writeln!(
                out,
                "  {} {} work={} ticks={} ns={}",
                report.key,
                artifact_label(report.artifact),
                report.metrics.work_units,
                report.metrics.elapsed_ticks,
                report.metrics.elapsed_nanos
            );
        }
        let _ = writeln!(out, "dependencies:");
        for edge in self.invalidation.artifact_edges() {
            let _ = writeln!(
                out,
                "  {} <- {}",
                artifact_label(edge.dependent),
                artifact_label(edge.dependency)
            );
        }
        out
    }
}
