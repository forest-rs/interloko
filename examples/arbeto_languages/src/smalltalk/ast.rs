//! Smalltalk syntax after resolving message precedence. All spans index
//! the original file, including when only a method region was parsed.

use arbeto::{CompiledGrammar, RuleNode, Span};

type Node<'s> = RuleNode<'static, 's>;

#[derive(Debug, PartialEq)]
pub(super) struct Method<'s> {
    pub source: &'s str,
    pub span: Span,
    pub header: Message,
    pub body: Vec<Expr>,
    pub comments: Vec<Span>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Message {
    pub span: Span,
    pub selector: Vec<Span>,
    pub arguments: Vec<Expr>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Expr {
    pub span: Span,
    pub kind: Kind,
}

#[derive(Debug, PartialEq)]
pub(super) enum Kind {
    Variable,
    Literal,
    Pragma,
    Temporaries(Vec<Span>),
    Return(Box<Expr>),
    Assign {
        target: Span,
        value: Box<Expr>,
    },
    Group(Box<Expr>),
    Block {
        parameters: Vec<Span>,
        body: Vec<Expr>,
    },
    Array(Vec<Expr>),
    Send {
        receiver: Box<Expr>,
        message: Message,
    },
    // Each arm starts again at the same receiver. Subsequent messages in
    // that arm are sent to the result of the previous message.
    Cascade {
        receiver: Box<Expr>,
        arms: Vec<Vec<Message>>,
    },
}

impl<'s> Method<'s> {
    pub fn lower(
        grammar: &CompiledGrammar<'static>,
        source: &'s str,
        span: Span,
        root: &Node<'_>,
    ) -> Result<Self, String> {
        let builder = Builder(grammar);
        let mut children = named(root);
        let pattern = children.next().ok_or("missing method pattern")?;
        let header = builder.message(named(pattern).next().ok_or("missing method selector")?)?;
        let body = builder.body(children.next().ok_or("missing method body")?)?;
        Ok(Self {
            source,
            span,
            header,
            body,
            comments: comments(source, span, root),
        })
    }

    pub fn text(&self, span: Span) -> &'s str {
        &self.source[span.start..span.end]
    }

    /// Visit the declaration, then sends in source order of their first part.
    pub fn visit_messages(&self, mut visit: impl FnMut(&Message)) {
        visit(&self.header);
        for statement in &self.body {
            statement.visit(&mut visit);
        }
    }
}

impl Expr {
    fn visit(&self, visit: &mut impl FnMut(&Message)) {
        match &self.kind {
            Kind::Variable | Kind::Literal | Kind::Pragma | Kind::Temporaries(_) => {}
            Kind::Assign { value, .. } | Kind::Return(value) | Kind::Group(value) => {
                value.visit(visit)
            }
            Kind::Block { body, .. } | Kind::Array(body) => {
                for item in body {
                    item.visit(visit);
                }
            }
            Kind::Send { receiver, message } => {
                receiver.visit(visit);
                message.visit(visit);
            }
            Kind::Cascade { receiver, arms } => {
                receiver.visit(visit);
                for message in arms.iter().flatten() {
                    message.visit(visit);
                }
            }
        }
    }
}

impl Message {
    fn visit(&self, visit: &mut impl FnMut(&Message)) {
        visit(self);
        for argument in &self.arguments {
            argument.visit(visit);
        }
    }
}

// Only skipped gaps can contain comments. Quotes in strings, symbols and
// character literals are already covered by terminal spans.
fn comments(source: &str, span: Span, root: &Node<'_>) -> Vec<Span> {
    let mut comments = Vec::new();
    let mut start = span.start;
    for end in root
        .walk()
        .filter(|n| n.is_anonymous())
        .map(|n| n.span)
        .chain([Span::new(span.end, span.end)])
    {
        let mut quotes = source[start..end.start].match_indices('"');
        while let (Some((open, _)), Some((close, _))) = (quotes.next(), quotes.next()) {
            comments.push(Span::new(start + open, start + close + 1));
        }
        start = end.end;
    }
    comments
}

fn named<'a, 's>(node: &'a Node<'s>) -> impl DoubleEndedIterator<Item = &'a Node<'s>> {
    node.children.iter().filter(|child| child.is_named())
}

struct Builder<'a>(&'a CompiledGrammar<'static>);

impl Builder<'_> {
    fn message(&self, node: &Node<'_>) -> Result<Message, String> {
        let action = node.action(self.0).ok_or("missing message action")?;
        let selector: Vec<_> = node
            .captures(action, "selector")
            .ok_or("missing selector capture")?
            .map(|part| part.span)
            .collect();
        if selector.is_empty() {
            return Err("empty selector".into());
        }
        let arguments = node
            .captures(action, "arguments")
            .into_iter()
            .flatten()
            .map(|arg| self.expr(arg))
            .collect::<Result<_, _>>()?;
        Ok(Message {
            span: node.span,
            selector,
            arguments,
        })
    }

    fn body(&self, node: &Node<'_>) -> Result<Vec<Expr>, String> {
        let mut result = Vec::new();
        for child in named(node) {
            match child.name() {
                Some("statements") => {
                    for item in named(child) {
                        result.push(self.expr(item)?);
                    }
                }
                Some("variable") => {} // Block parameters.
                _ => result.push(self.expr(child)?),
            }
        }
        Ok(result)
    }

    fn expr(&self, node: &Node<'_>) -> Result<Expr, String> {
        let mut children = named(node);
        let mut first = || children.next().ok_or("missing expression");
        let kind = match node.name() {
            Some("variable") => Kind::Variable,
            Some("literal") => Kind::Literal,
            Some("pragma") => Kind::Pragma,
            Some("temporaries") => Kind::Temporaries(children.map(|v| v.span).collect()),
            Some("return") => Kind::Return(Box::new(self.expr(first()?)?)),
            Some("expression") => {
                let mut value = self.expr(children.next_back().ok_or("missing value")?)?;
                for target in children.rev() {
                    value = Expr {
                        span: target.span.cover(value.span),
                        kind: Kind::Assign {
                            target: target.span,
                            value: Box::new(value),
                        },
                    };
                }
                return Ok(value);
            }
            Some("primary") => {
                let inner = first()?;
                if !inner.is_rule("expression") {
                    return self.expr(inner);
                }
                Kind::Group(Box::new(self.expr(inner)?))
            }
            Some("block") => Kind::Block {
                parameters: children
                    .filter(|c| c.is_rule("variable"))
                    .map(|v| v.span)
                    .collect(),
                body: self.body(node)?,
            },
            Some("dynamic-array") => {
                Kind::Array(children.map(|e| self.expr(e)).collect::<Result<_, _>>()?)
            }
            Some("unary-expression" | "binary-expression" | "keyword-expression") => {
                let mut receiver = self.expr(first()?)?;
                for send in children {
                    receiver = receiver.send(self.message(send)?);
                }
                return Ok(receiver);
            }
            Some("cascade") => {
                let mut receiver = self.expr(first()?)?;
                let mut initial = named(first()?);
                let last = initial.next_back().ok_or("empty cascade")?;
                // In 'stream contents size; printString', both messages
                // target the result of 'stream contents'.
                for send in initial {
                    receiver = receiver.send(self.message(send)?);
                }
                let mut arms = vec![vec![self.message(last)?]];
                for arm in children {
                    arms.push(
                        named(arm)
                            .map(|m| self.message(m))
                            .collect::<Result<_, _>>()?,
                    );
                }
                Kind::Cascade {
                    receiver: Box::new(receiver),
                    arms,
                }
            }
            other => return Err(format!("unexpected Smalltalk expression {other:?}")),
        };
        Ok(Expr {
            span: node.span,
            kind,
        })
    }
}

impl Expr {
    fn send(self, message: Message) -> Self {
        Self {
            span: self.span.cover(message.span),
            kind: Kind::Send {
                receiver: Box::new(self),
                message,
            },
        }
    }
}
