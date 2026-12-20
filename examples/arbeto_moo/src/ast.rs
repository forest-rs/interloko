//! One arena for the entire verb. Children are stored before their parent,
//! so a single forward pass can compute facts for every subtree.

use std::ops::{Index, Range};

use arbeto::{RuleNode, Span};

type Syntax<'s> = RuleNode<'static, 's>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NodeId(usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Verb,
    Block,
    Empty,
    Expression,
    Return,
    If,
    ElseIf,
    Else,
    For,
    While,
    Fork,
    Break,
    Continue,
    Try,
    Except,
    Finally,
    Codes,
    Any,
    Assign,
    Scatter,
    Required,
    Optional,
    Rest,
    Conditional,
    Binary,
    Unary,
    Operator,
    Group,
    Name,
    Number,
    String,
    Object,
    Error,
    List,
    Map,
    Entry,
    Let,
    Const,
    Global,
    First,
    Last,
    Index,
    Slice,
    Range,
    Property,
    Call,
    System,
    Builtin,
    Pass,
    Arguments,
    Splice,
    Catch,
}

pub(crate) struct Node {
    pub kind: Kind,
    pub span: Span,
    edges: Range<usize>,
}

#[derive(Default)]
pub(crate) struct Ast {
    nodes: Vec<Node>,
    edges: Vec<NodeId>,
}

impl std::fmt::Display for NodeId {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "n{}", self.0)
    }
}

impl Index<NodeId> for Ast {
    type Output = Node;
    fn index(&self, id: NodeId) -> &Node {
        &self.nodes[id.0]
    }
}

impl Ast {
    pub fn lower(syntax: &Syntax<'_>) -> Result<Self, String> {
        let mut builder = Builder::default();
        let root = builder.lower(syntax, false)?;
        debug_assert_eq!(root, builder.ast.root());
        Ok(builder.ast)
    }

    pub fn root(&self) -> NodeId {
        NodeId(self.nodes.len() - 1)
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        &self.edges[self[id].edges.clone()]
    }

    pub fn ids(&self) -> impl Iterator<Item = NodeId> {
        (0..self.nodes.len()).map(NodeId)
    }

    fn is_target(&self, mut id: NodeId) -> bool {
        // Only the outermost subscript can be a slice. Indexed writes
        // need somewhere to store the updated collection.
        if self[id].kind == Kind::Scatter {
            return true;
        }
        while self[id].kind == Kind::Group {
            id = self.children(id)[0];
        }
        if self[id].kind == Kind::Slice {
            id = self.children(id)[0];
        }
        while matches!(self[id].kind, Kind::Index | Kind::Group) {
            id = self.children(id)[0];
        }
        matches!(self[id].kind, Kind::Name | Kind::Property)
    }

    #[cfg(test)]
    pub fn check(&self, syntax: &Syntax<'_>) {
        assert_eq!(self[self.root()].kind, Kind::Verb);
        let mut incoming = vec![0; self.nodes.len()];
        for parent in self.ids() {
            assert!(syntax.text_at(self[parent].span).is_some());
            let mut pos = self[parent].span.start;
            for &child in self.children(parent) {
                assert!(child.0 < parent.0);
                assert!(self[parent].span.contains_span(self[child].span));
                assert!(pos <= self[child].span.start);
                pos = self[child].span.end;
                incoming[child.0] += 1;
            }
        }
        assert_eq!(incoming.pop(), Some(0));
        assert!(incoming.iter().all(|&count| count == 1));
    }

    fn push(&mut self, kind: Kind, span: Span, children: &[NodeId]) -> NodeId {
        let start = self.edges.len();
        self.edges.extend_from_slice(children);
        let id = NodeId(self.nodes.len());
        self.nodes.push(Node {
            kind,
            span,
            edges: start..self.edges.len(),
        });
        id
    }
}

// Scratch storage for variable-length lists. No per-node child allocation.
#[derive(Default)]
struct Builder {
    ast: Ast,
    pending: Vec<NodeId>,
}

fn named<'a, 's>(n: &'a Syntax<'s>) -> impl Iterator<Item = &'a Syntax<'s>> {
    n.children.iter().filter(|child| child.is_named())
}

fn first<'a, 's>(n: &'a Syntax<'s>) -> &'a Syntax<'s> {
    named(n).next().expect("required child in verb grammar")
}

impl Builder {
    fn lower(&mut self, n: &Syntax<'_>, in_index: bool) -> Result<NodeId, String> {
        use Kind::*;
        let name = n.name().expect("named syntax node");
        let mut children = named(n);
        let kind = match name {
            "name" | "pass" => Name,
            "error" => Error,
            "object" => Object,
            "string" => String,
            "number" => Number,
            "first" if in_index => First,
            "first" => {
                return Err(format!(
                    "bare ^ outside a subscript at byte {}",
                    n.span.start
                ));
            }
            "last" if in_index => Last,
            "last" => {
                return Err(format!(
                    "bare $ outside a subscript at byte {}",
                    n.span.start
                ));
            }
            "equals" | "prefix" => Operator,
            "statement" if children.next().is_none() => Empty,
            "statement" | "atom" | "member" => return self.lower(first(n), in_index),
            "conditional" if children.nth(1).is_none() => return self.lower(first(n), in_index),
            "argument" if n.alternative_name.is_none() => return self.lower(first(n), in_index),
            "unary" if n.alternative_name == Some("postfix") => {
                let mut receiver = self.lower(first(n), in_index)?;
                for suffix in named(n).skip(1) {
                    let part = first(suffix);
                    let kind = match part.name() {
                        Some("property") => Property,
                        Some("call") => Call,
                        Some("subscript") if named(part).nth(1).is_some() => Slice,
                        Some("subscript") => Index,
                        _ => unreachable!("postfix grammar"),
                    };
                    receiver = self.branch(
                        part,
                        kind,
                        Some(receiver),
                        in_index || matches!(kind, Index | Slice),
                    )?;
                }
                return Ok(receiver);
            }
            "expr" | "logic" | "comparison" | "bitwise" | "shift" | "sum" | "product" | "power" => {
                // The grammar groups powers and assignments on the right.
                // Iterated tails at the other levels fold to the left.
                let mut left = self.lower(children.next().unwrap(), in_index)?;
                while let Some(op) = children.next() {
                    let kind = if name == "expr" { Assign } else { Binary };
                    if kind == Assign && !self.ast.is_target(left) {
                        return Err(format!(
                            "invalid assignment target at byte {}",
                            n.span.start
                        ));
                    }
                    let operator = self.ast.push(Operator, op.span, &[]);
                    let right = self.lower(children.next().expect("right operand"), in_index)?;
                    let span = self.ast[left].span.cover(self.ast[right].span);
                    left = self.ast.push(kind, span, &[left, operator, right]);
                }
                return Ok(left);
            }
            "system" => {
                let marker = self
                    .ast
                    .push(System, Span::new(n.span.start, n.span.start + 1), &[]);
                let kind = if children.any(|c| c.is_rule("parens")) {
                    Call
                } else {
                    Property
                };
                return self.branch(n, kind, Some(marker), in_index);
            }
            _ => return self.branch(n, branch_kind(n)?, None, in_index),
        };
        Ok(self.ast.push(kind, n.span, &[]))
    }

    fn branch(
        &mut self,
        node: &Syntax<'_>,
        kind: Kind,
        receiver: Option<NodeId>,
        in_index: bool,
    ) -> Result<NodeId, String> {
        let start = self.pending.len();
        let mut span = node.span;
        if let Some(id) = receiver {
            self.pending.push(id);
            span = span.cover(self.ast[id].span);
        }
        for child in named(node) {
            if child.is_rule("end-of-verb") || child.name().unwrap().starts_with("kw-") {
                continue;
            }
            if child.is_rule("arguments") || child.is_rule("binding") {
                for arg in named(child) {
                    let id = self.lower(arg, in_index)?;
                    self.pending.push(id);
                }
            } else {
                let id = self.lower(child, in_index)?;
                self.pending.push(id);
            }
        }
        let ids = &self.pending[start..];
        if kind == Kind::Scatter
            && ids
                .iter()
                .filter(|&&id| self.ast[id].kind == Kind::Rest)
                .count()
                > 1
        {
            return Err(format!("multiple rest targets at byte {}", span.start));
        }
        let id = self.ast.push(kind, span, ids);
        self.pending.truncate(start);
        Ok(id)
    }
}

fn branch_kind(node: &Syntax<'_>) -> Result<Kind, String> {
    use Kind::*;
    Ok(match (node.name().unwrap(), node.alternative_name) {
        ("verb", _) => Verb,
        ("block", _) => Block,
        ("expression-statement", _) => Expression,
        ("return", _) => Return,
        ("branch", _) => If,
        ("else-if", _) => ElseIf,
        ("otherwise", _) => Else,
        ("loop", Some("for" | "pair")) => For,
        ("map", _) => Map,
        ("entry", _) => Entry,
        ("declaration", Some("let")) => Let,
        ("declaration", Some("const")) => Const,
        ("declaration", Some("global")) => Global,
        ("loop", Some("while")) => While,
        ("jump", Some("break")) => Break,
        ("jump", Some("continue")) => Continue,
        ("fork", _) => Fork,
        ("attempt", _) => Try,
        ("handler", _) => Except,
        ("cleanup", _) => Finally,
        ("codes", Some("any")) => Any,
        ("codes", _) => Codes,
        ("unary", Some("prefix")) => Unary,
        ("conditional", _) => Conditional,
        ("target", Some("optional")) => Optional,
        ("target", Some("required")) => Required,
        ("target", Some("rest")) => Rest,
        ("scatter", _) => Scatter,
        ("group" | "condition", _) => Group,
        ("list", _) => List,
        ("range", _) => Range,
        ("parens", _) => Arguments,
        ("builtin", Some("pass")) => Pass,
        ("builtin", _) => Builtin,
        ("argument", Some("splice")) => Splice,
        ("catch", _) => Catch,
        other => return Err(format!("unexpected grammar node {other:?}")),
    })
}
