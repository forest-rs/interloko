//! Surface AST lowered from the milestone-0 CST.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::grammar_frontend::{
    FrontendBinaryOp, FrontendExpression, FrontendForm, FrontendFormKind, StagedParseRegion,
};
use crate::identity::{AstNodeId, DefinitionId, DefinitionKind, SourceFileId};
use crate::syntax::{CstElement, CstKind, CstNode, Span, SyntaxTree, TokenKind};
use interloko_model::sealing::Sealing;
use interloko_model::{FloatBits, Number32, SingleFloatBits};

/// AST module containing function definitions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Module {
    /// Source file identity.
    pub source_file: SourceFileId,
    /// Class definitions in source order.
    pub classes: Vec<Class>,
    /// Generic function declarations in source order.
    pub generics: Vec<Generic>,
    /// Method definitions in source order.
    pub methods: Vec<Method>,
    /// Function definitions in source order.
    pub functions: Vec<Function>,
    /// Immutable top-level constant definitions in source order.
    pub constants: Vec<Constant>,
    /// AST lowering diagnostics.
    pub diagnostics: Vec<Diagnostic>,
}

/// Function definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Function {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Function name.
    pub name: String,
    /// Required parameters in source order.
    pub params: Vec<FunctionParam>,
    /// `#key` parameters, after the required ones, in source order.
    pub keywords: Vec<KeywordParam>,
    /// Dylan's `#rest` parameter, after the required ones: bound to a
    /// `<vector>` of the arguments after them. It declares no type.
    pub rest: Option<FunctionParam>,
    /// Optional declared return value types.
    pub return_type: Option<ResultAnnotation>,
    /// Function body.
    pub body: Block,
    /// `define strict ...`: typing must prove every check the compiler
    /// inserts into this definition's body (see [`crate::typing`]'s
    /// *Strict typing*), rather than leave it to the runtime.
    pub strict: bool,
    /// Source span.
    pub span: Span,
}

/// Immutable top-level constant definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Constant {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Constant name, conventionally including a leading `$`.
    pub name: String,
    /// Optional value type annotation.
    pub type_annotation: Option<TypeExpr>,
    /// Initializer expression.
    pub value: Expr,
    /// `define strict ...`: typing must prove every check the compiler
    /// inserts into this definition's body (see [`crate::typing`]'s
    /// *Strict typing*), rather than leave it to the runtime.
    pub strict: bool,
    /// Source span.
    pub span: Span,
}

/// `#key` parameter of a function, method or generic: `name`,
/// `name :: <type>` or `name :: <type> = default`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeywordParam {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Parameter name, which is also its keyword: `name:` passes it.
    pub name: String,
    /// Optional declared type.
    pub type_annotation: Option<TypeExpr>,
    /// The value when a call does not pass the keyword, when written.
    pub default: Option<Expr>,
    /// Source span.
    pub span: Span,
}

/// Required function parameter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionParam {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Parameter name.
    pub name: String,
    /// Optional declared parameter type.
    pub type_annotation: Option<TypeExpr>,
    /// Source span.
    pub span: Span,
}

/// Source type expression: what a `::` or `=>` annotation, a method
/// parameter's specializer, or the type argument of `as` or `instance?`
/// names.
///
/// Each variant is one form of type the surface syntax can write. A future
/// type constructor (a union, `false-or`) is a new variant, and every
/// consumer that matches on this enum must then decide what it means there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TypeExpr {
    /// A class or other named type, such as `<circle>` or `<i32>`.
    Named {
        /// Type name, including angle brackets.
        name: String,
        /// Source span.
        span: Span,
    },
    /// The class objects naming a class or one of its subclasses:
    /// `class <shape>`.
    ClassObject {
        /// Bounding class name, including angle brackets.
        name: String,
        /// Source span, from `class` to the name.
        span: Span,
    },
    /// A callable value with a signature: `callable(<integer>) => <circle>`.
    Callable {
        /// Parameter and result types.
        signature: CallableTypeExpr,
        /// Source span, from `callable` to the last result type.
        span: Span,
    },
    /// A limited type: `limited(<integer>, min: 0, max: 255)`.
    Limited(LimitedTypeExpr),
    /// A union type: `type-union(<a>, <b>)`, whose values are those of any
    /// member.
    Union {
        /// The member types, in source order.
        members: Vec<TypeExpr>,
        /// Source span, from `type-union` to the closing parenthesis.
        span: Span,
    },
    /// `false-or(<a>)`: `<a>`'s values or `#f`, the union of the type and
    /// `singleton(#f)`.
    FalseOr {
        /// The type besides `#f`.
        base: Box<TypeExpr>,
        /// Source span, from `false-or` to the closing parenthesis.
        span: Span,
    },
    /// A singleton type: `singleton(#f)`, whose one value is the literal.
    Singleton {
        /// The value.
        value: SingletonLiteral,
        /// Source span, from `singleton` to the closing parenthesis.
        span: Span,
    },
}

/// The value a `singleton(...)` type holds: a literal types name exactly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SingletonLiteral {
    /// `#t` or `#f`.
    Boolean(bool),
    /// An `<integer>` literal, possibly negative.
    Integer(i64),
    /// Any other literal, as written, which types cannot name yet.
    Unsupported(String),
}

impl TypeExpr {
    /// Returns the source span of the whole expression.
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Named { span, .. }
            | Self::ClassObject { span, .. }
            | Self::Callable { span, .. }
            | Self::Limited(LimitedTypeExpr { span, .. })
            | Self::Union { span, .. }
            | Self::FalseOr { span, .. }
            | Self::Singleton { span, .. } => *span,
        }
    }

    /// Returns the name a [`Self::Named`] type writes.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Named { name, .. } => Some(name),
            _ => None,
        }
    }
}

/// Source callable type signature.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallableTypeExpr {
    /// Parameter types in call order.
    pub params: Vec<TypeExpr>,
    /// `#key` parameters after them, `name :: <type>`, in declaration
    /// order.
    pub keywords: Vec<(String, TypeExpr)>,
    /// Result types in return order.
    pub results: ResultAnnotation,
}

/// Source `limited(<base>, min: m, max: n)` type, as written: the values
/// of `base` within the bounds its options give.
///
/// The options are kept in source order and unvalidated; semantic lowering
/// accepts `min:` and `max:`, each at most once, with an `<integer>`
/// literal, and either may be omitted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LimitedTypeExpr {
    /// The limited type, such as `<integer>`.
    pub base: Box<TypeExpr>,
    /// Keyword options in source order, such as `min: 0`.
    pub options: Vec<TypeOption>,
    /// Source span, from `limited` to the closing parenthesis.
    pub span: Span,
}

impl LimitedTypeExpr {
    /// Returns the value of the first option named `keyword` that has one.
    #[must_use]
    pub fn bound(&self, keyword: &str) -> Option<i64> {
        self.options
            .iter()
            .find(|option| option.keyword == keyword)
            .and_then(|option| option.value)
    }
}

/// One `keyword: value` option of a type constructor such as `limited`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypeOption {
    /// Keyword without its colon, such as `min`.
    pub keyword: String,
    /// The value as written, such as `-1`.
    pub text: String,
    /// The value, or `None` when the text is not an `<integer>` literal.
    pub value: Option<i64>,
    /// Source span, from the keyword to the value.
    pub span: Span,
}

/// Source result annotation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResultAnnotation {
    /// Result value types in return order.
    pub values: Vec<TypeExpr>,
    /// Source span.
    pub span: Span,
}

impl core::fmt::Display for TypeExpr {
    /// Writes the type as source would spell it: `<circle>`,
    /// `class <shape>`, `callable(<integer>) => <circle>`,
    /// `limited(<integer>, min: 0, max: 255)`, `type-union(<a>, <b>)`,
    /// `false-or(<a>)` or `singleton(#f)`.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Named { name, .. } => f.write_str(name),
            Self::ClassObject { name, .. } => write!(f, "class {name}"),
            Self::Callable { signature, .. } => {
                f.write_str("callable(")?;
                for (index, param) in signature.params.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{param}")?;
                }
                for (index, (name, ty)) in signature.keywords.iter().enumerate() {
                    if index > 0 || !signature.params.is_empty() {
                        f.write_str(", ")?;
                    }
                    if index == 0 {
                        f.write_str("#key ")?;
                    }
                    write!(f, "{name} :: {ty}")?;
                }
                write!(f, ") => {}", signature.results)
            }
            Self::Limited(limited) => {
                write!(f, "limited({}", limited.base)?;
                for option in &limited.options {
                    write!(f, ", {}: {}", option.keyword, option.text)?;
                }
                f.write_str(")")
            }
            Self::Union { members, .. } => {
                f.write_str("type-union(")?;
                for (index, member) in members.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{member}")?;
                }
                f.write_str(")")
            }
            Self::FalseOr { base, .. } => write!(f, "false-or({base})"),
            Self::Singleton { value, .. } => match value {
                SingletonLiteral::Boolean(true) => f.write_str("singleton(#t)"),
                SingletonLiteral::Boolean(false) => f.write_str("singleton(#f)"),
                SingletonLiteral::Integer(value) => write!(f, "singleton({value})"),
                SingletonLiteral::Unsupported(text) => write!(f, "singleton({text})"),
            },
        }
    }
}

impl core::fmt::Display for ResultAnnotation {
    /// Writes the annotation as source would spell it: one value bare,
    /// any other number parenthesized.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if let [value] = self.values.as_slice() {
            return write!(f, "{value}");
        }
        f.write_str("(")?;
        for (index, value) in self.values.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{value}")?;
        }
        f.write_str(")")
    }
}

/// Class definition with nominal slots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Class {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Class name, including Dylan-style angle brackets.
    pub name: String,
    /// Explicit superclass name, including Dylan-style angle brackets.
    ///
    /// `None` means the source omitted a superclass list; semantic lowering
    /// normalizes that to the `<object>` root.
    pub superclass: Option<String>,
    /// Source span for the explicit superclass name, or the class name span
    /// when no superclass was written.
    pub superclass_span: Span,
    /// `define sealed class` or the default `open`: whether the class may
    /// gain direct subclasses from outside its source.
    pub sealing: Sealing,
    /// `define abstract class`: the class has no direct instances. The
    /// default, `concrete`, may be written too.
    pub is_abstract: bool,
    /// Slot declarations in source order.
    pub slots: Vec<Slot>,
    /// Source span.
    pub span: Span,
}

/// Slot declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Slot {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Slot name.
    pub name: String,
    /// Optional declared slot type: a class, a class object, or a callable
    /// signature.
    ///
    /// Missing types default to Dylan's top `<object>` value category during
    /// semantic lowering.
    pub type_annotation: Option<TypeExpr>,
    /// Source span for the optional slot type, or the slot name span when the
    /// declaration is untyped.
    pub type_span: Span,
    /// Optional external construction keyword without the trailing colon.
    ///
    /// Missing keywords default to the slot name.
    pub init_keyword: Option<String>,
    /// Source span for the optional construction keyword, or the slot name span
    /// when the declaration uses the default keyword.
    pub init_keyword_span: Span,
    /// Whether the construction keyword was declared with
    /// `required-init-keyword:`.
    pub required_init_keyword: bool,
    /// How the slot's value is computed when construction omits it, if it
    /// has a default.
    pub init: Option<SlotInit>,
    /// Slot allocation policy. Only instance slots are supported in this slice.
    pub allocation: SlotAllocation,
    /// Slot mutability metadata.
    pub mutability: SlotMutability,
    /// Source span.
    pub span: Span,
}

/// A slot's default: the value a `make` that does not pass the slot's
/// keyword gives it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotInit {
    /// Which of Dylan's forms gives the default.
    pub kind: SlotInitKind,
    /// The expression the form writes.
    pub value: Expr,
    /// Source span of the whole form, `= expr` or the option.
    pub span: Span,
}

/// Dylan's three ways of giving a slot a default.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotInitKind {
    /// `slot x = expr`: `expr` is evaluated at each `make` that takes it.
    Expression,
    /// `init-value: expr`: `expr` is evaluated once, and every instance
    /// that takes it shares its value.
    Value,
    /// `init-function: f`: `f` is called with no arguments at each `make`
    /// that takes it.
    Function,
}

impl SlotInitKind {
    /// The form as source writes it, for diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Expression => "= expression",
            Self::Value => "init-value:",
            Self::Function => "init-function:",
        }
    }
}

/// Slot allocation policy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotAllocation {
    /// One value per constructed object instance.
    Instance,
}

/// Slot mutability metadata.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotMutability {
    /// Slot declared with ordinary `slot`.
    Mutable,
    /// Slot declared with `constant slot`.
    Constant,
}

/// Generic function declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Generic {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Generic function name.
    pub name: String,
    /// Required parameters in source order.
    pub params: Vec<GenericParam>,
    /// `#key` parameters every method accepts, after the required ones.
    pub keywords: Vec<KeywordParam>,
    /// Optional declared result value types.
    pub return_type: Option<ResultAnnotation>,
    /// `define sealed generic` or the default `open`: whether the generic
    /// may gain methods from outside its source.
    pub sealing: Sealing,
    /// `define strict generic`: every method of the generic is held to
    /// strict typing, as if each were `define strict method`.
    pub strict: bool,
    /// Source span.
    pub span: Span,
}

/// Generic function parameter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GenericParam {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Parameter name.
    pub name: String,
    /// Optional declared parameter type.
    pub type_annotation: Option<TypeExpr>,
    /// Source span.
    pub span: Span,
}

/// Method definition specialized on nominal classes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Method {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Generic function name this method implements.
    pub name: String,
    /// Specialized parameters in call order.
    pub params: Vec<MethodParam>,
    /// `#key` parameters, a subset of its generic's, after the required ones.
    pub keywords: Vec<KeywordParam>,
    /// Optional declared method result value types.
    pub return_type: Option<ResultAnnotation>,
    /// Method body.
    pub body: Block,
    /// `define strict ...`: typing must prove every check the compiler
    /// inserts into this definition's body (see [`crate::typing`]'s
    /// *Strict typing*), rather than leave it to the runtime.
    pub strict: bool,
    /// Source span.
    pub span: Span,
}

/// Method parameter with a nominal specializer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodParam {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Parameter name.
    pub name: String,
    /// The parameter's specializer: a class, or a limited type restating
    /// its generic's.
    ///
    /// `<object>` is normalized by semantic lowering because the current
    /// semantic top value is not a nominal class id. `None` when the source
    /// gave no class, which lowering to the AST has already reported.
    pub specializer: Option<TypeExpr>,
    /// Source span.
    pub span: Span,
}

/// Function body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Block {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// `let` bindings and expressions evaluated for effect, in source order.
    pub statements: Vec<Statement>,
    /// Final result expression.
    pub result: Expr,
    /// Source span.
    pub span: Span,
}

impl Block {
    /// The body's `let` bindings, in source order.
    pub fn lets(&self) -> impl Iterator<Item = &Let> {
        self.statements
            .iter()
            .filter_map(|statement| match statement {
                Statement::Let(binding) => Some(&**binding),
                Statement::Expr(_) | Statement::Local(_) => None,
            })
    }
}

/// One statement of a body, before its result expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Statement {
    /// A `let` binding, scoped to the rest of the body.
    Let(Box<Let>),
    /// `expression;`: evaluated for its effects, its values discarded.
    Expr(Expr),
    /// Dylan's `local method name (…) … end, method other (…) … end;`:
    /// methods bound to their names for the rest of the body. Each may
    /// call itself and the others, which are in scope in every body of the
    /// group.
    Local(Vec<LocalMethod>),
}

/// One method of a [`Statement::Local`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalMethod {
    /// Stable definition identity for the local binding.
    pub definition: DefinitionId,
    /// The name the method is bound to.
    pub name: String,
    /// The method, an [`Expr::Function`].
    pub function: Expr,
    /// Source span of the name.
    pub span: Span,
}

/// Whether some method of the local method group `methods` calls or
/// mentions a method of the group, itself included: then each is bound
/// before any is made, as a closure that calls one must capture it.
#[must_use]
pub fn local_methods_recursive(methods: &[LocalMethod]) -> bool {
    let mut assigned = Vec::new();
    let mut captured = Vec::new();
    for method in methods {
        collect_names(&method.function, false, &mut assigned, &mut captured);
    }
    methods.iter().any(|method| captured.contains(&method.name))
}

/// When a conditional loop runs its body.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LoopKind {
    /// `while (test) … end`: while the test is `#t`.
    While,
    /// `until (test) … end`: until the test is `#t`.
    Until,
}

/// Where a numeric `for` clause stops, and which way it counts.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ForBound {
    /// `to bound`: through `bound`, counting up for a step of zero or more
    /// and down for a negative one.
    To,
    /// `below bound`: while the variable is less than `bound`.
    Below,
    /// `above bound`: while the variable is greater than `bound`.
    Above,
}

impl ForBound {
    /// The word that introduces the bound.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::To => "to",
            Self::Below => "below",
            Self::Above => "above",
        }
    }
}

/// The clause of a numeric `for` loop:
/// `name from start (to|below|above bound)? (by step)?`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NumericFor {
    /// The iteration variable, bound afresh for each iteration.
    pub binding: LetBinding,
    /// First value, evaluated once.
    pub start: Box<Expr>,
    /// Where counting stops, evaluated once; without one the loop counts
    /// until something exits it.
    pub bound: Option<(ForBound, Box<Expr>)>,
    /// Amount added after each iteration, evaluated once; `1` when absent.
    pub step: Option<Box<Expr>>,
    /// Source span of the clause.
    pub span: Span,
}

/// A collection clause of a `for` loop: `name in collection`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollectionFor {
    /// The iteration variable, bound to each element in turn.
    pub binding: LetBinding,
    /// The collection, evaluated once.
    pub collection: Box<Expr>,
    /// Source span of the clause.
    pub span: Span,
}

/// One clause of a `for` loop. A loop with several stops when the first of
/// them finishes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ForClause {
    /// `i from a to b by s`.
    Numeric(NumericFor),
    /// `x in c`.
    Collection(CollectionFor),
}

impl ForClause {
    /// The clause's iteration variable.
    #[must_use]
    pub const fn binding(&self) -> &LetBinding {
        match self {
            Self::Numeric(clause) => &clause.binding,
            Self::Collection(clause) => &clause.binding,
        }
    }

    /// The expressions the clause evaluates once before the loop, in order.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        let exprs: [Option<&Expr>; 3] = match self {
            Self::Numeric(clause) => [
                Some(&clause.start),
                clause.bound.as_ref().map(|(_, bound)| &**bound),
                clause.step.as_deref(),
            ],
            Self::Collection(clause) => [Some(&clause.collection), None, None],
        };
        exprs.into_iter().flatten()
    }
}

/// Local binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Let {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Stable definition identity for the local binding.
    pub definition: DefinitionId,
    /// Local name.
    pub name: String,
    /// Binding pattern introduced by this let.
    pub pattern: LetPattern,
    /// Optional value type annotation.
    pub type_annotation: Option<TypeExpr>,
    /// Bound value expression.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// Local binding pattern.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LetPattern {
    /// One local binding.
    Name(LetBinding),
    /// Positional multiple-value destructuring.
    Tuple {
        /// Bound names in result order.
        bindings: Vec<LetBinding>,
        /// Source span.
        span: Span,
    },
}

/// One local introduced by a let binding pattern.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LetBinding {
    /// Stable definition identity for the local binding.
    pub definition: DefinitionId,
    /// Local name.
    pub name: String,
    /// Optional declared local type.
    pub type_annotation: Option<TypeExpr>,
    /// Source span of the binding name.
    pub span: Span,
}

/// Binary operator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BinaryOp {
    /// Addition.
    Add,
    /// Subtraction.
    Sub,
    /// Multiplication.
    Mul,
    /// Division.
    Div,
    /// Wrapping addition, `+%`.
    WrappingAdd,
    /// Wrapping subtraction, `-%`.
    WrappingSub,
    /// Wrapping multiplication, `*%`.
    WrappingMul,
    /// Exponentiation, `^`.
    Pow,
}

/// Integer comparison operator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CompareOp {
    /// Equality.
    Eq,
    /// Strictly less than.
    Lt,
    /// Less than or equal.
    Le,
    /// Strictly greater than.
    Gt,
    /// Greater than or equal.
    Ge,
}

/// `~test`, Dylan's negation of a `<boolean>`: `if (test) #f else #t end`,
/// every node of it with the identity `id` and the span `span`.
#[must_use]
pub(crate) fn negation(id: AstNodeId, test: Expr, span: Span) -> Expr {
    let constant = |value: bool| Block {
        id,
        statements: Vec::new(),
        result: Expr::Bool { id, value, span },
        span,
    };
    Expr::If {
        id,
        arms: vec![CondArm {
            span,
            test,
            body: constant(false),
        }],
        else_body: Some(Box::new(constant(true))),
        span,
    }
}

/// Surface expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Expr {
    /// Integer literal.
    Number {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Parsed value.
        value: i64,
        /// Source span.
        span: Span,
    },
    /// Float literal, parsed to the nearest IEEE 754 binary64 value.
    Float {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Parsed value, compared by bit pattern.
        value: FloatBits,
        /// Source span.
        span: Span,
    },
    /// Literal with a 32-bit type suffix, such as `7u32` or `1.5f32`.
    Number32 {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Parsed value; `f32` literals round once to the nearest binary32.
        value: Number32,
        /// Source span.
        span: Span,
    },
    /// Boolean literal.
    Bool {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Parsed value.
        value: bool,
        /// Source span.
        span: Span,
    },
    /// String literal.
    String {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Decoded string value.
        value: String,
        /// Source span.
        span: Span,
    },
    /// Character literal, such as `'a'` or `'\u{1F600}'`.
    Character {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Decoded Unicode scalar value.
        value: char,
        /// Source span.
        span: Span,
    },
    /// Symbol literal.
    Symbol {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Symbol name without the leading `#`.
        name: String,
        /// Source span.
        span: Span,
    },
    /// Immutable vector literal.
    Vector {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Ordered element expressions.
        elements: Vec<Expr>,
        /// Source span.
        span: Span,
    },
    /// Anonymous function: a `method (params) => results body end` expression.
    Function {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Function parameters.
        params: Vec<FunctionParam>,
        /// Dylan's `#rest` parameter, after the others: bound to a
        /// `<vector>` of the arguments after them.
        rest: Option<Box<FunctionParam>>,
        /// Optional declared return value types.
        return_type: Option<ResultAnnotation>,
        /// Function body.
        body: Box<Block>,
        /// Source span.
        span: Span,
    },
    /// Name reference.
    Name {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Referenced name.
        name: String,
        /// Source span.
        span: Span,
    },
    /// Class name expression.
    ClassName {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Referenced class name.
        class_name: String,
        /// Source span.
        span: Span,
    },
    /// A type written as an expression, whose value is a type object:
    /// `limited(<integer>, min: 0, max: 255)`. A type name such as `<i32>`
    /// is a [`Self::ClassName`].
    TypeLiteral {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// The type.
        target: TypeExpr,
        /// Source span.
        span: Span,
    },
    /// The kernel's checked cast or conversion, `as(type, value)`, which
    /// code the compiler writes uses and no binding or definition of the
    /// program can shadow. Source `as(…)` is a [`Self::Call`] of `as`.
    Cast {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Target type: a class or limited type.
        target: TypeExpr,
        /// Value to cast.
        value: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// A call of a name, which sem resolves: a local or captured binding,
    /// then a definition of the program, then the kernel's built-in of the
    /// name. Element access writes one by a kernel-only name: `x[i]` calls
    /// the kernel's `element` ([`KERNEL_ELEMENT`]) and `x[i] := v` its
    /// `element-setter` ([`KERNEL_ELEMENT_SETTER`]).
    Call {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Callee name.
        callee: String,
        /// Positional argument expressions.
        args: Vec<Expr>,
        /// Keyword arguments, such as `default: 0`, in source order.
        keywords: Vec<KeywordArg>,
        /// Source span.
        span: Span,
    },
    /// Call of the value an operand evaluates to, as Dylan calls any
    /// operand: `f(1)(2)`, `node.operator.apply(x)`, `table[k](x)`. A call
    /// of a name is [`Self::Call`].
    ValueCall {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// The operand whose value is called, evaluated before the
        /// arguments.
        callee: Box<Expr>,
        /// Positional argument expressions.
        args: Vec<Expr>,
        /// Keyword arguments, such as `default: 0`, in source order.
        keywords: Vec<KeywordArg>,
        /// Source span.
        span: Span,
    },
    /// The kernel's `signal(condition)`, which code the compiler writes
    /// uses and no binding or definition of the program can shadow. Source
    /// `signal(…)` is a [`Self::Call`] of `signal`.
    Signal {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Condition object expression.
        condition: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// The kernel's `make(<class>, slot: value)`, which code the compiler
    /// writes uses and no binding or definition of the program can shadow.
    /// Source `make(…)` is a [`Self::Call`] of `make`.
    MakeObject {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Class object expression.
        class: Box<Expr>,
        /// Keyword slot initializers.
        fields: Vec<KeywordArg>,
        /// Source span.
        span: Span,
    },
    /// Object slot read.
    SlotRead {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Receiver expression.
        receiver: Box<Expr>,
        /// Slot name.
        slot: String,
        /// Source span.
        span: Span,
    },
    /// Object slot assignment through `receiver.slot := value`.
    SlotAssign {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Receiver expression.
        receiver: Box<Expr>,
        /// Slot name.
        slot: String,
        /// Assigned value expression.
        value: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Local assignment through `name := value`, whose value is the new
    /// value.
    Assign {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Assigned local name.
        name: String,
        /// Span of the assigned name.
        name_span: Span,
        /// Assigned value expression.
        value: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Conditional loop, `while (test) body end` or `until (test) body end`.
    /// It produces no values.
    Loop {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Whether the body runs while or until the test holds.
        kind: LoopKind,
        /// `<boolean>` test, evaluated before each iteration.
        test: Box<Expr>,
        /// Loop body; its locals are scoped to one iteration.
        body: Box<Block>,
        /// Source span.
        span: Span,
    },
    /// `for` loop: `for (i from a below b by s) body end`, `for (x in c)
    /// body end`, or several clauses at once. It produces no values.
    For {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// The loop's clauses, in order.
        clauses: Vec<ForClause>,
        /// Loop body; its locals, the iteration variable's binding among
        /// them, are scoped to one iteration.
        body: Box<Block>,
        /// Source span.
        span: Span,
    },
    /// Binary expression.
    Binary {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Operator.
        op: BinaryOp,
        /// Left operand.
        lhs: alloc::boxed::Box<Expr>,
        /// Right operand.
        rhs: alloc::boxed::Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Prefix integer negation expression.
    UnaryMinus {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Negated expression.
        expr: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Integer comparison expression.
    Compare {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Comparison operator.
        op: CompareOp,
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Identity test, `==`: whether both operands are the same object.
    Identical {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// `lhs | rhs`, Dylan's short-circuit disjunction: `lhs`'s value when
    /// it is true, otherwise `rhs`'s, which runs only then.
    ///
    /// `lhs & rhs` needs no form of its own: it is `if (lhs) rhs else #f
    /// end`, whose value is `#f` or `rhs`'s.
    Or {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Left operand, evaluated first.
        lhs: Box<Expr>,
        /// Right operand, evaluated only when `lhs` is `#f`.
        rhs: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// `if (test) body elseif (test) body … else body end`.
    ///
    /// The arms are tried in order and the first whose test is true runs.
    /// Without an `else`, the expression produces no values and each arm's
    /// values are discarded.
    If {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// The `if` arm, then one arm per `elseif`, in source order.
        arms: Vec<CondArm>,
        /// Body run when no test is true, when an `else` is written.
        else_body: Option<Box<Block>>,
        /// Source span.
        span: Span,
    },
    /// `unless (test) body end`: runs `body` when `test` is false.
    ///
    /// Produces no values; the body's values are discarded.
    Unless {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Boolean test.
        condition: Box<Expr>,
        /// Body run when the test is false.
        body: Box<Block>,
        /// Source span.
        span: Span,
    },
    /// `case test => body; … otherwise => body; end`.
    ///
    /// The first arm whose test is true runs. Without an `otherwise`, the
    /// expression produces no values and each arm's values are discarded.
    Case {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// The `test => body` arms in source order.
        arms: Vec<CondArm>,
        /// Body run when no test is true, when an `otherwise` is written.
        otherwise: Option<Box<Block>>,
        /// Source span.
        span: Span,
    },
    /// `select (target by test) key, key => body; … otherwise => body; end`.
    ///
    /// The target is evaluated once. The arms are tried in order, and an arm
    /// runs when one of its keys matches the target: when `test(target,
    /// key)` is true, or `target == key` without `by`. Without an
    /// `otherwise`, a target that matches no key signals a `<select-error>`.
    Select {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// The value the keys are matched against.
        target: Box<Expr>,
        /// The `by` test, when one is written; `==` otherwise.
        test: Option<Box<Expr>>,
        /// The `key, key => body` arms in source order.
        arms: Vec<SelectArm>,
        /// Body run when no key matches, when an `otherwise` is written.
        otherwise: Option<Box<Block>>,
        /// Source span.
        span: Span,
    },
    /// Recoverable condition handler expression.
    Handle {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Handled body expression.
        body: Box<Expr>,
        /// Restart clause.
        restart: Restart,
        /// Source span.
        span: Span,
    },
    /// Dylan-style `block () body cleanup cleanup-body end`.
    ///
    /// The body's value is the block's value. The cleanup body runs whenever
    /// control leaves the body, normally or by a non-local transfer, and its
    /// value is discarded.
    Block {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Exit procedure bound for the body, as in `block (exit) … end`.
        exit: Option<BlockExit>,
        /// Protected body.
        body: Box<Block>,
        /// Cleanup body, when present.
        cleanup: Option<Box<Block>>,
        /// Source span.
        span: Span,
    },
    /// Placeholder for malformed syntax.
    Error {
        /// Stable-ish AST node identity.
        id: AstNodeId,
        /// Source span.
        span: Span,
    },
}

impl Block {
    /// Visits the expressions this body evaluates directly, in order: each
    /// statement's, then the result.
    pub fn for_each_expr<'e>(&'e self, mut visit: impl FnMut(&'e Expr)) {
        for statement in &self.statements {
            match statement {
                Statement::Let(binding) => visit(&binding.value),
                Statement::Expr(expr) => visit(expr),
                Statement::Local(methods) => {
                    for method in methods {
                        visit(&method.function);
                    }
                }
            }
        }
        visit(&self.result);
    }

    /// Whether a `:=` in this body, outside any closure in it, assigns a
    /// local called `name`; see [`Expr::assigns`].
    #[must_use]
    pub fn assigns(&self, name: &str) -> bool {
        let mut found = false;
        self.for_each_expr(|expr| found |= expr.assigns(name));
        found
    }
}

/// The names of the locals in a definition's `body` that must live in
/// shared cells: those `:=` assigns, anywhere, and a closure (or a
/// handler's restart guard, which runs as one) refers to.
///
/// This goes by name, so a local shadowing one of these names lives in a
/// cell too; a cell holds the same values, only more slowly.
#[must_use]
pub fn shared_local_names(body: &Block) -> Vec<String> {
    let mut assigned = Vec::new();
    let mut captured = Vec::new();
    body.for_each_expr(|expr| collect_names(expr, false, &mut assigned, &mut captured));
    assigned.retain(|name| captured.contains(name));
    assigned
}

/// [`shared_local_names`] for a definition whose body is one expression,
/// such as a constant's or a slot's initial value.
#[must_use]
pub fn shared_local_names_in(value: &Expr) -> Vec<String> {
    let mut assigned = Vec::new();
    let mut captured = Vec::new();
    collect_names(value, false, &mut assigned, &mut captured);
    assigned.retain(|name| captured.contains(name));
    assigned
}

fn collect_names(
    expr: &Expr,
    in_closure: bool,
    assigned: &mut Vec<String>,
    captured: &mut Vec<String>,
) {
    let note = |names: &mut Vec<String>, name: &str| {
        if !names.iter().any(|known| known == name) {
            names.push(name.into());
        }
    };
    match expr {
        Expr::Assign { name, .. } => {
            note(assigned, name);
            if in_closure {
                note(captured, name);
            }
        }
        // A call names its callee, which may be a local callable.
        Expr::Name { name, .. } | Expr::Call { callee: name, .. } if in_closure => {
            note(captured, name);
        }
        Expr::Function { body, .. } => {
            body.for_each_expr(|expr| collect_names(expr, true, assigned, captured));
            return;
        }
        Expr::Handle { body, restart, .. } => {
            collect_names(body, in_closure, assigned, captured);
            if let Some(guard) = &restart.guard {
                collect_names(guard, true, assigned, captured);
            }
            collect_names(&restart.body, in_closure, assigned, captured);
            return;
        }
        _ => {}
    }
    expr.for_each_child(|child| collect_names(child, in_closure, assigned, captured));
}

impl Expr {
    /// Visits this expression's direct subexpressions in evaluation order,
    /// including those of the bodies it contains. A function expression's
    /// body is code of its own and is not visited.
    pub fn for_each_child<'e>(&'e self, mut visit: impl FnMut(&'e Self)) {
        match self {
            Self::Assign { value: inner, .. }
            | Self::Cast { value: inner, .. }
            | Self::Signal {
                condition: inner, ..
            }
            | Self::SlotRead {
                receiver: inner, ..
            }
            | Self::UnaryMinus { expr: inner, .. } => visit(inner),
            Self::Loop { test, body, .. } => {
                visit(test);
                body.for_each_expr(visit);
            }
            Self::For { clauses, body, .. } => {
                clauses
                    .iter()
                    .flat_map(ForClause::exprs)
                    .for_each(&mut visit);
                body.for_each_expr(visit);
            }
            Self::Vector { elements, .. } => elements.iter().for_each(visit),
            Self::Call { args, keywords, .. } => {
                args.iter().for_each(&mut visit);
                keywords.iter().for_each(|keyword| visit(&keyword.value));
            }
            Self::ValueCall {
                callee,
                args,
                keywords,
                ..
            } => {
                visit(callee);
                args.iter().for_each(&mut visit);
                keywords.iter().for_each(|keyword| visit(&keyword.value));
            }
            Self::MakeObject { class, fields, .. } => {
                visit(class);
                fields.iter().for_each(|field| visit(&field.value));
            }
            Self::SlotAssign {
                receiver: lhs,
                value: rhs,
                ..
            }
            | Self::Binary { lhs, rhs, .. }
            | Self::Compare { lhs, rhs, .. }
            | Self::Identical { lhs, rhs, .. }
            | Self::Or { lhs, rhs, .. } => {
                visit(lhs);
                visit(rhs);
            }
            Self::If {
                arms,
                else_body: default,
                ..
            }
            | Self::Case {
                arms,
                otherwise: default,
                ..
            } => {
                for arm in arms {
                    visit(&arm.test);
                    arm.body.for_each_expr(&mut visit);
                }
                if let Some(body) = default {
                    body.for_each_expr(&mut visit);
                }
            }
            Self::Unless {
                condition, body, ..
            } => {
                visit(condition);
                body.for_each_expr(visit);
            }
            Self::Select {
                target,
                test,
                arms,
                otherwise,
                ..
            } => {
                visit(target);
                if let Some(test) = test {
                    visit(test);
                }
                for arm in arms {
                    arm.keys.iter().for_each(&mut visit);
                    arm.body.for_each_expr(&mut visit);
                }
                if let Some(body) = otherwise {
                    body.for_each_expr(&mut visit);
                }
            }
            Self::Handle { body, restart, .. } => {
                visit(body);
                if let Some(guard) = &restart.guard {
                    visit(guard);
                }
                visit(&restart.body);
            }
            Self::Block { body, cleanup, .. } => {
                body.for_each_expr(&mut visit);
                if let Some(cleanup) = cleanup {
                    cleanup.for_each_expr(&mut visit);
                }
            }
            Self::Number { .. }
            | Self::Float { .. }
            | Self::Number32 { .. }
            | Self::Bool { .. }
            | Self::String { .. }
            | Self::Character { .. }
            | Self::Symbol { .. }
            | Self::Function { .. }
            | Self::Name { .. }
            | Self::ClassName { .. }
            | Self::TypeLiteral { .. }
            | Self::Error { .. } => {}
        }
    }

    /// Whether a `:=` in this expression, outside any closure in it,
    /// assigns a local called `name`.
    ///
    /// This goes by name, so it also sees assignments of other locals
    /// that shadow it. A closure's body is not searched: an assignment
    /// there runs when the closure is called.
    #[must_use]
    pub fn assigns(&self, name: &str) -> bool {
        if let Self::Assign { name: assigned, .. } = self
            && assigned == name
        {
            return true;
        }
        let mut found = false;
        self.for_each_child(|child| found |= child.assigns(name));
        found
    }

    /// Returns this expression's stable-ish AST node id.
    #[must_use]
    pub const fn id(&self) -> AstNodeId {
        match self {
            Self::Number { id, .. }
            | Self::Float { id, .. }
            | Self::Number32 { id, .. }
            | Self::Bool { id, .. }
            | Self::String { id, .. }
            | Self::Character { id, .. }
            | Self::Symbol { id, .. }
            | Self::Vector { id, .. }
            | Self::Function { id, .. }
            | Self::Name { id, .. }
            | Self::ClassName { id, .. }
            | Self::TypeLiteral { id, .. }
            | Self::Cast { id, .. }
            | Self::Call { id, .. }
            | Self::ValueCall { id, .. }
            | Self::Signal { id, .. }
            | Self::MakeObject { id, .. }
            | Self::SlotRead { id, .. }
            | Self::SlotAssign { id, .. }
            | Self::Assign { id, .. }
            | Self::Loop { id, .. }
            | Self::For { id, .. }
            | Self::Binary { id, .. }
            | Self::UnaryMinus { id, .. }
            | Self::Compare { id, .. }
            | Self::Identical { id, .. }
            | Self::Or { id, .. }
            | Self::If { id, .. }
            | Self::Unless { id, .. }
            | Self::Case { id, .. }
            | Self::Select { id, .. }
            | Self::Handle { id, .. }
            | Self::Block { id, .. }
            | Self::Error { id, .. } => *id,
        }
    }

    /// Returns this expression's source span.
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Number { span, .. }
            | Self::Float { span, .. }
            | Self::Number32 { span, .. }
            | Self::Bool { span, .. }
            | Self::String { span, .. }
            | Self::Character { span, .. }
            | Self::Symbol { span, .. }
            | Self::Vector { span, .. }
            | Self::Function { span, .. }
            | Self::Name { span, .. }
            | Self::ClassName { span, .. }
            | Self::TypeLiteral { span, .. }
            | Self::Cast { span, .. }
            | Self::Call { span, .. }
            | Self::ValueCall { span, .. }
            | Self::Signal { span, .. }
            | Self::MakeObject { span, .. }
            | Self::SlotRead { span, .. }
            | Self::SlotAssign { span, .. }
            | Self::Assign { span, .. }
            | Self::Loop { span, .. }
            | Self::For { span, .. }
            | Self::Binary { span, .. }
            | Self::UnaryMinus { span, .. }
            | Self::Compare { span, .. }
            | Self::Identical { span, .. }
            | Self::Or { span, .. }
            | Self::If { span, .. }
            | Self::Unless { span, .. }
            | Self::Case { span, .. }
            | Self::Select { span, .. }
            | Self::Handle { span, .. }
            | Self::Block { span, .. }
            | Self::Error { span, .. } => *span,
        }
    }
}

/// One arm of a conditional: `(test) body` in an `if` or `elseif`, or
/// `test => body` in a `case`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CondArm {
    /// Boolean test.
    pub test: Expr,
    /// Body run when the test is true.
    pub body: Block,
    /// Source span, from the arm's keyword or test through its body.
    pub span: Span,
}

/// One arm of a `select`: `key, key => body`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectArm {
    /// Keys matched against the target, in order.
    pub keys: Vec<Expr>,
    /// Body run when a key matches.
    pub body: Block,
    /// Source span, from the first key through the body.
    pub span: Span,
}

/// Restart clause for a lexical condition handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Restart {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Optional handler-local name bound to the signaled condition object.
    pub condition_name: Option<String>,
    /// Source span for the optional condition binding name.
    pub condition_span: Span,
    /// Nominal condition class handled by this restart.
    pub class_name: String,
    /// Guard evaluated on the signalling stack before the restart is taken;
    /// `#f` declines and the search continues outward.
    pub guard: Option<Box<Expr>>,
    /// Handler expression evaluated when a matching condition is signaled.
    pub body: Box<Expr>,
    /// Source span.
    pub span: Span,
}

/// Exit procedure binding of a `block` expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockExit {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Bound local name.
    pub name: String,
    /// Source span of the name.
    pub span: Span,
}

/// Keyword argument used by object construction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeywordArg {
    /// Stable-ish AST node identity.
    pub id: AstNodeId,
    /// Keyword name.
    pub name: String,
    /// Argument value.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// The kernel-only name of the built-in `values`, which the compiler
/// writes for an empty body, a division or the iteration protocol's calls.
/// A `%` cannot appear in a source name, so no binding or definition of
/// the program's own `values` can capture it.
pub(crate) const KERNEL_VALUES: &str = "%values";

/// Lowers a syntax tree to a surface AST.
#[must_use]
pub fn lower(tree: &SyntaxTree) -> Module {
    let mut lowering = Lowering {
        tree,
        diagnostics: tree.diagnostics.clone(),
    };
    lowering.lower_module()
}

/// Lowers syntax plus structured frontend forms emitted by staged grammar adapters.
///
/// The syntax tree remains the product of parsing the source file itself. The
/// staged forms are appended as compiler-generated AST definitions carrying
/// spans from their source regions. Materialized Loko for those forms is only a
/// debug projection and is not reparsed as a definition stream.
#[must_use]
pub fn lower_with_frontend_forms(
    tree: &SyntaxTree,
    staged_regions: &[StagedParseRegion],
) -> Module {
    let mut module = lower(tree);
    if staged_regions.is_empty() {
        return module;
    }

    let mut lowering = FrontendFormLowering {
        source_file: tree.source_file,
        diagnostics: Vec::new(),
    };
    for region in staged_regions {
        for (form_index, form) in region.forms.iter().enumerate() {
            lowering.lower_form(form, &region.object_slug, form_index, &mut module);
        }
    }
    module.diagnostics.extend(lowering.diagnostics);
    module
}

struct Lowering<'tree> {
    tree: &'tree SyntaxTree,
    diagnostics: Vec<Diagnostic>,
}

/// The adjectives of one definition; see `Lowering::adjectives`.
#[derive(Default)]
struct Adjectives {
    sealing: Sealing,
    is_abstract: bool,
    strict: bool,
}

impl<'tree> Lowering<'tree> {
    fn lower_module(&mut self) -> Module {
        let classes = self
            .tree
            .root
            .child_nodes(CstKind::Class)
            .map(|node| self.lower_class(node))
            .collect();
        let generics = self
            .tree
            .root
            .child_nodes(CstKind::Generic)
            .map(|node| self.lower_generic(node))
            .collect();
        let methods = self
            .tree
            .root
            .child_nodes(CstKind::Method)
            .map(|node| self.lower_method(node))
            .collect();
        let functions = self
            .tree
            .root
            .child_nodes(CstKind::Function)
            .map(|node| self.lower_function(node))
            .collect();
        let constants = self
            .tree
            .root
            .child_nodes(CstKind::Constant)
            .map(|node| self.lower_constant(node))
            .collect();
        Module {
            source_file: self.tree.source_file,
            classes,
            generics,
            methods,
            functions,
            constants,
            diagnostics: self.diagnostics.clone(),
        }
    }

    fn lower_class(&mut self, node: &CstNode) -> Class {
        let type_names = self.token_texts(node, TokenKind::TypeName);
        let name_span = type_names.first().map_or(node.span, |(span, _)| *span);
        let name = type_names
            .first()
            .map_or_else(String::new, |(_, text)| (*text).to_string());
        let superclass = type_names.get(1).map(|(_, text)| (*text).to_string());
        let superclass_span = type_names.get(1).map_or(name_span, |(span, _)| *span);
        let mut slots = Vec::new();
        for slot in node.child_nodes(CstKind::SlotDecl) {
            slots.push(self.lower_slot(&name, slot));
        }
        let adjectives = self.adjectives(node, TokenKind::Class);
        Class {
            id: self.ast_id(node),
            definition: self.definition(DefinitionKind::Class, &name, ""),
            name,
            superclass,
            superclass_span,
            sealing: adjectives.sealing,
            is_abstract: adjectives.is_abstract,
            slots,
            span: node.span,
        }
    }

    /// Reads the adjectives written between `define` and the definition
    /// keyword `keyword`, such as `sealed abstract` in `define sealed
    /// abstract class`, reporting a repeated adjective or two that
    /// contradict each other. The grammar admits only the adjectives the
    /// definition takes.
    fn adjectives(&mut self, node: &CstNode, keyword: TokenKind) -> Adjectives {
        let mut seen: Vec<(Span, &'tree str)> = Vec::new();
        for child in &node.children {
            let CstElement::Token(index) = child else {
                continue;
            };
            let token = self.tree.tokens[*index];
            if token.kind == keyword {
                break;
            }
            if token.kind == TokenKind::Ident {
                seen.push((token.span, token.text(&self.tree.source)));
            }
        }
        let mut adjectives = Adjectives::default();
        for (index, (span, word)) in seen.iter().enumerate() {
            let earlier = &seen[..index];
            if earlier.iter().any(|(_, other)| other == word) {
                self.diagnostics.push(
                    Diagnostic::error(*span, DiagnosticCode::AstDuplicateAdjective)
                        .with_arg(DiagnosticArg::text("adjective", *word)),
                );
                continue;
            }
            let opposite = match *word {
                "sealed" => Some("open"),
                "open" => Some("sealed"),
                "abstract" => Some("concrete"),
                "concrete" => Some("abstract"),
                _ => None,
            };
            if let Some(opposite) = opposite
                && earlier.iter().any(|(_, other)| *other == opposite)
            {
                self.diagnostics.push(
                    Diagnostic::error(*span, DiagnosticCode::AstConflictingAdjectives)
                        .with_arg(DiagnosticArg::text("adjective", *word))
                        .with_arg(DiagnosticArg::text("other", opposite)),
                );
                continue;
            }
            match *word {
                "sealed" => adjectives.sealing = Sealing::Sealed,
                "abstract" => adjectives.is_abstract = true,
                "strict" => adjectives.strict = true,
                _ => {}
            }
        }
        adjectives
    }

    fn lower_slot(&mut self, class_name: &str, node: &CstNode) -> Slot {
        let Some((span, text)) = self.first_token_text(node, TokenKind::Ident) else {
            return Slot {
                id: self.ast_id(node),
                definition: self.definition(DefinitionKind::Slot, "", class_name),
                name: String::new(),
                type_annotation: None,
                type_span: node.span,
                init_keyword: None,
                init_keyword_span: node.span,
                required_init_keyword: false,
                init: None,
                allocation: SlotAllocation::Instance,
                mutability: SlotMutability::Mutable,
                span: node.span,
            };
        };
        let name = text.to_string();
        let slot_type = node.children.iter().find_map(|child| match child {
            CstElement::Token(index) if self.tree.tokens[*index].kind == TokenKind::DoubleColon => {
                self.type_annotation_after(node, *index)
            }
            _ => None,
        });
        let mut init_keyword = None;
        let mut init_keyword_span = span;
        let mut required_init_keyword = false;
        // The keyword option written, for a conflict with another.
        let mut keyword_option: Option<&'static str> = None;
        // `slot x = expr` is the one expression child of the slot itself.
        let mut init = node.children.iter().find_map(|child| match child {
            CstElement::Node(expr) if !expr.kind.is_role() && expr.kind != CstKind::SlotOption => {
                Some(SlotInit {
                    kind: SlotInitKind::Expression,
                    value: self.lower_expr(expr),
                    span: expr.span,
                })
            }
            _ => None,
        });
        for option in node.child_nodes(CstKind::SlotOption) {
            let idents = self.ident_tokens(option);
            let Some((option_span, option_name)) = idents.first() else {
                continue;
            };
            let option_span = *option_span;
            let option_name = (*option_name).to_string();
            let slot_keyword = option
                .child_nodes(CstKind::SlotKeyword)
                .next()
                .and_then(|keyword| self.first_token_text(keyword, TokenKind::Ident));
            match option_name.as_str() {
                "init-keyword" | "required-init-keyword" => {
                    let Some((keyword_span, keyword_name)) = slot_keyword else {
                        self.diagnostics.push(
                            Diagnostic::error(
                                option_span,
                                DiagnosticCode::AstSlotOptionRequiresKeyword,
                            )
                            .with_arg(DiagnosticArg::text("option", format!("{option_name}:"))),
                        );
                        continue;
                    };
                    let label = if option_name == "init-keyword" {
                        "init-keyword:"
                    } else {
                        "required-init-keyword:"
                    };
                    // As in Dylan, a slot has one construction keyword.
                    if let Some(other) = keyword_option {
                        self.slot_option_conflict(option.span, &name, label, other);
                        continue;
                    }
                    keyword_option = Some(label);
                    init_keyword = Some((*keyword_name).to_string());
                    init_keyword_span = keyword_span;
                    required_init_keyword = option_name == "required-init-keyword";
                }
                "init-value" | "init-function" => {
                    let kind = if option_name == "init-value" {
                        SlotInitKind::Value
                    } else {
                        SlotInitKind::Function
                    };
                    let Some(expr) = option.children.iter().find_map(|child| match child {
                        CstElement::Node(expr) if !expr.kind.is_role() => {
                            Some(self.lower_expr(expr))
                        }
                        _ => None,
                    }) else {
                        self.diagnostics.push(
                            Diagnostic::error(
                                option_span,
                                DiagnosticCode::AstSlotInitValueRequiresExpression,
                            )
                            .with_arg(DiagnosticArg::text("option", kind.label())),
                        );
                        continue;
                    };
                    // As in Dylan, a slot has at most one default.
                    if let Some(other) = &init {
                        let other = other.kind.label();
                        self.slot_option_conflict(option.span, &name, kind.label(), other);
                        continue;
                    }
                    init = Some(SlotInit {
                        kind,
                        value: expr,
                        span: option.span,
                    });
                }
                _ => self.diagnostics.push(
                    Diagnostic::error(option_span, DiagnosticCode::AstUnsupportedSlotOption)
                        .with_arg(DiagnosticArg::text("option", format!("{option_name}:"))),
                ),
            }
        }
        // As in Dylan, a required keyword leaves no use for a default.
        if required_init_keyword && let Some(default) = &init {
            self.slot_option_conflict(
                default.span,
                &name,
                default.kind.label(),
                "required-init-keyword:",
            );
            init = None;
        }
        Slot {
            id: self.ast_id(node),
            definition: self.definition(DefinitionKind::Slot, &name, class_name),
            name,
            type_span: slot_type
                .as_ref()
                .map_or(span, |annotation| annotation.span()),
            type_annotation: slot_type,
            init_keyword,
            init_keyword_span,
            required_init_keyword,
            init,
            allocation: SlotAllocation::Instance,
            mutability: if self.has_token(node, TokenKind::Constant) {
                SlotMutability::Constant
            } else {
                SlotMutability::Mutable
            },
            span,
        }
    }

    /// Reports that `slot` writes both the slot option `option` and
    /// `other`, which exclude each other, at `span`.
    fn slot_option_conflict(&mut self, span: Span, slot: &str, option: &str, other: &str) {
        self.diagnostics.push(
            Diagnostic::error(span, DiagnosticCode::AstSlotOptionConflict)
                .with_arg(DiagnosticArg::text("slot", slot))
                .with_arg(DiagnosticArg::text("option", option))
                .with_arg(DiagnosticArg::text("other", other)),
        );
    }

    fn ident_tokens<'a>(&'a self, node: &'a CstNode) -> Vec<(Span, &'a str)> {
        node.children
            .iter()
            .filter_map(|child| match child {
                CstElement::Token(index) if self.tree.tokens[*index].kind == TokenKind::Ident => {
                    let token = self.tree.tokens[*index];
                    Some((token.span, token.text(&self.tree.source)))
                }
                _ => None,
            })
            .collect()
    }

    fn lower_generic(&mut self, node: &CstNode) -> Generic {
        let mut name = String::new();
        let mut saw_generic_keyword = false;
        let mut params = Vec::new();
        let mut keywords = Vec::new();
        let mut return_type = None;
        let mut saw_result_arrow = false;

        for child in &node.children {
            match child {
                CstElement::Token(index) if self.tree.tokens[*index].kind == TokenKind::Generic => {
                    saw_generic_keyword = true;
                }
                CstElement::Token(index)
                    if saw_generic_keyword
                        && self.tree.tokens[*index].kind == TokenKind::Ident
                        && name.is_empty() =>
                {
                    name = self.tree.tokens[*index].text(&self.tree.source).to_string();
                }
                CstElement::Token(index)
                    if self.tree.tokens[*index].kind == TokenKind::Arrow && !saw_result_arrow =>
                {
                    // The first arrow introduces the result annotation; any
                    // later one belongs to a callable type within it.
                    saw_result_arrow = true;
                    return_type = self.result_annotation_after(node, *index);
                    self.report_rest_results(node, *index);
                }
                CstElement::Node(child_node) if child_node.kind == CstKind::ParameterList => {
                    params = self.lower_generic_params(child_node);
                    keywords = self.lower_keyword_params(child_node);
                    self.refuse_rest_param(child_node);
                }
                _ => {}
            }
        }

        let adjectives = self.adjectives(node, TokenKind::Generic);
        Generic {
            id: self.ast_id(node),
            definition: self.definition(DefinitionKind::Generic, &name, ""),
            name,
            params,
            keywords,
            return_type,
            sealing: adjectives.sealing,
            strict: adjectives.strict,
            span: node.span,
        }
    }

    fn lower_method(&mut self, node: &CstNode) -> Method {
        let mut return_type = None;
        if let Some(params) = node.child_nodes(CstKind::ParameterList).next() {
            self.refuse_rest_param(params);
        }
        let params = node
            .child_nodes(CstKind::ParameterList)
            .next()
            .map_or_else(Vec::new, |params| self.lower_method_params(params));
        let keywords = node
            .child_nodes(CstKind::ParameterList)
            .next()
            .map_or_else(Vec::new, |params| self.lower_keyword_params(params));
        for child in &node.children {
            if let CstElement::Token(index) = child
                && self.tree.tokens[*index].kind == TokenKind::Arrow
            {
                // The first arrow introduces the result annotation; any
                // later one belongs to a callable type within it.
                return_type = self.result_annotation_after(node, *index);
                self.report_rest_results(node, *index);
                break;
            }
        }
        let body = node
            .child_nodes(CstKind::Body)
            .next()
            .map(|body| self.lower_block(body))
            .unwrap_or_else(|| Block {
                id: self.ast_id(node),
                statements: Vec::new(),
                result: Expr::Error {
                    id: self.ast_id(node),
                    span: node.span,
                },
                span: node.span,
            });
        let name = self.definition_name_after(node, TokenKind::Method);
        let specializers = params
            .iter()
            .map(|param| {
                param
                    .specializer
                    .as_ref()
                    .map_or_else(String::new, ToString::to_string)
            })
            .collect::<Vec<_>>()
            .join(",");
        let definition = self.definition(DefinitionKind::Method, &name, &specializers);
        let strict = self.adjectives(node, TokenKind::Method).strict;
        Method {
            id: self.ast_id(node),
            definition,
            name,
            params,
            keywords,
            return_type,
            body,
            strict,
            span: node.span,
        }
    }

    fn lower_function(&mut self, node: &CstNode) -> Function {
        let mut name = String::new();
        let mut saw_function_keyword = false;
        let mut params = Vec::new();
        let mut keywords = Vec::new();
        let mut rest = None;
        let mut return_type = None;
        let mut saw_result_arrow = false;
        let mut body = None;

        for child in &node.children {
            match child {
                CstElement::Token(index)
                    if self.tree.tokens[*index].kind == TokenKind::Function =>
                {
                    saw_function_keyword = true;
                }
                CstElement::Token(index)
                    if saw_function_keyword
                        && self.tree.tokens[*index].kind == TokenKind::Ident
                        && name.is_empty() =>
                {
                    name = self.tree.tokens[*index].text(&self.tree.source).to_string();
                }
                CstElement::Token(index)
                    if self.tree.tokens[*index].kind == TokenKind::Arrow && !saw_result_arrow =>
                {
                    // The first arrow introduces the result annotation; any
                    // later one belongs to a callable type within it.
                    saw_result_arrow = true;
                    return_type = self.result_annotation_after(node, *index);
                    self.report_rest_results(node, *index);
                }
                CstElement::Token(_) => {}
                CstElement::Node(child_node) if child_node.kind == CstKind::ParameterList => {
                    params = self.lower_function_params(child_node);
                    keywords = self.lower_keyword_params(child_node);
                    rest = self.lower_rest_param(child_node);
                }
                CstElement::Node(child_node) if child_node.kind == CstKind::Body => {
                    body = Some(self.lower_block(child_node));
                }
                _ => {}
            }
        }

        let body = body.unwrap_or_else(|| Block {
            id: self.ast_id(node),
            statements: Vec::new(),
            result: Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
            span: node.span,
        });

        let strict = self.adjectives(node, TokenKind::Function).strict;
        Function {
            id: self.ast_id(node),
            definition: self.definition(DefinitionKind::Function, &name, ""),
            name,
            params,
            keywords,
            rest,
            return_type,
            body,
            strict,
            span: node.span,
        }
    }

    fn lower_constant(&mut self, node: &CstNode) -> Constant {
        let name = self.definition_name_after(node, TokenKind::Constant);
        let type_annotation = node.children.iter().find_map(|child| match child {
            CstElement::Token(index) if self.tree.tokens[*index].kind == TokenKind::DoubleColon => {
                self.type_annotation_after(node, *index)
            }
            _ => None,
        });
        let value = node
            .children
            .iter()
            .find_map(|child| match child {
                CstElement::Node(expr) if !expr.kind.is_role() => Some(self.lower_expr(expr)),
                _ => None,
            })
            .unwrap_or_else(|| Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            });
        let strict = self.adjectives(node, TokenKind::Constant).strict;
        Constant {
            id: self.ast_id(node),
            definition: self.definition(DefinitionKind::Constant, &name, ""),
            name,
            type_annotation,
            value,
            strict,
            span: node.span,
        }
    }

    fn lower_generic_params(&self, node: &CstNode) -> Vec<GenericParam> {
        let tokens = self.node_token_indices(node);
        let mut params = Vec::new();
        let mut index = 0;
        while index < tokens.len() {
            let token_index = tokens[index];
            let token = self.tree.tokens[token_index];
            if token.kind != TokenKind::Ident {
                index += 1;
                continue;
            }
            let name = token.text(&self.tree.source).to_string();
            let type_annotation = if tokens
                .get(index + 1)
                .is_some_and(|next| self.tree.tokens[*next].kind == TokenKind::DoubleColon)
            {
                let parsed = self.type_annotation_from_tokens(&tokens, index + 2);
                if let Some((annotation, next)) = parsed {
                    index = next;
                    Some(annotation)
                } else {
                    index += 1;
                    None
                }
            } else {
                index += 1;
                None
            };
            params.push(GenericParam {
                id: AstNodeId::child(node.id, 1, &name),
                name,
                type_annotation,
                span: token.span,
            });
        }
        params
    }

    /// Lowers the `#rest` parameter of the parameter list `node`, if it
    /// has one. It takes no type, which is reported, and no `#key`
    /// parameters with it yet.
    fn lower_rest_param(&mut self, node: &CstNode) -> Option<FunctionParam> {
        let rest = node.child_nodes(CstKind::RestParameter).next()?;
        let name = rest.child_nodes(CstKind::ParameterName).next()?;
        let text = self.tree.source[name.span.start..name.span.end].to_string();
        if self.has_token(rest, TokenKind::DoubleColon) {
            self.diagnostics.push(Diagnostic::error(
                rest.span,
                DiagnosticCode::AstRestParameterType,
            ));
        }
        if let Some(keyword) = node.child_nodes(CstKind::KeywordParameter).next() {
            self.diagnostics.push(Diagnostic::error(
                keyword.span,
                DiagnosticCode::AstRestWithKeywords,
            ));
        }
        Some(FunctionParam {
            id: AstNodeId::child(node.id, 4, &text),
            name: text,
            type_annotation: None,
            span: name.span,
        })
    }

    /// Reports the `#rest` parameter of a generic's or method's parameter
    /// list `node`, which they cannot take yet.
    fn refuse_rest_param(&mut self, node: &CstNode) {
        if let Some(rest) = node.child_nodes(CstKind::RestParameter).next() {
            self.diagnostics.push(Diagnostic::error(
                rest.span,
                DiagnosticCode::AstGenericRestParameter,
            ));
        }
    }

    /// Lowers the `#key` parameters of the parameter list `node`.
    fn lower_keyword_params(&mut self, node: &CstNode) -> Vec<KeywordParam> {
        let mut keywords = Vec::new();
        for keyword in node.child_nodes(CstKind::KeywordParameter) {
            let name = keyword
                .child_nodes(CstKind::KeywordParameterName)
                .next()
                .map(|name| self.tree.source[name.span.start..name.span.end].to_string())
                .unwrap_or_default();
            let tokens = self.node_token_indices(keyword);
            let type_annotation = tokens
                .iter()
                .position(|index| self.tree.tokens[*index].kind == TokenKind::DoubleColon)
                .and_then(|marker| self.type_annotation_from_tokens(&tokens, marker + 1))
                .map(|(annotation, _)| annotation);
            let default = keyword
                .children
                .iter()
                .find_map(|child| match child {
                    CstElement::Node(expr) if !expr.kind.is_role() => Some(expr),
                    _ => None,
                })
                .map(|expr| self.lower_expr(expr));
            keywords.push(KeywordParam {
                id: AstNodeId::child(node.id, 3, &name),
                name,
                type_annotation,
                default,
                span: keyword.span,
            });
        }
        keywords
    }

    fn lower_function_params(&self, node: &CstNode) -> Vec<FunctionParam> {
        let tokens = self.node_token_indices(node);
        let mut params = Vec::new();
        let mut index = 0;
        while index < tokens.len() {
            let token_index = tokens[index];
            let token = self.tree.tokens[token_index];
            if token.kind != TokenKind::Ident {
                index += 1;
                continue;
            }
            let name = token.text(&self.tree.source).to_string();
            let type_annotation = if tokens
                .get(index + 1)
                .is_some_and(|next| self.tree.tokens[*next].kind == TokenKind::DoubleColon)
            {
                let parsed = self.type_annotation_from_tokens(&tokens, index + 2);
                if let Some((annotation, next)) = parsed {
                    index = next;
                    Some(annotation)
                } else {
                    index += 1;
                    None
                }
            } else {
                index += 1;
                None
            };
            params.push(FunctionParam {
                id: AstNodeId::child(node.id, 1, &name),
                name,
                type_annotation,
                span: token.span,
            });
        }
        params
    }

    fn lower_method_params(&mut self, node: &CstNode) -> Vec<MethodParam> {
        let tokens = self.node_token_indices(node);
        let mut params = Vec::new();
        let mut index = 0;
        while index < tokens.len() {
            let token = self.tree.tokens[tokens[index]];
            if token.kind != TokenKind::Ident {
                index += 1;
                continue;
            }
            let name = token.text(&self.tree.source).to_string();
            let annotation = if tokens
                .get(index + 1)
                .is_some_and(|next| self.tree.tokens[*next].kind == TokenKind::DoubleColon)
            {
                self.type_annotation_from_tokens(&tokens, index + 2)
            } else {
                None
            };
            index = annotation.as_ref().map_or(index + 1, |(_, next)| *next);
            // A method specializes each parameter on a class, or restates
            // its generic's limited type; a class object or callable type
            // names no class to dispatch on. As in Dylan, a parameter that
            // writes no type is specialized on `<object>`.
            let specializer = match annotation {
                Some((annotation @ TypeExpr::Limited(_), _)) => Some(annotation),
                Some((annotation, _)) => {
                    let class = self.class_annotation_name(&annotation, "method parameter", &name);
                    (!class.is_empty()).then_some(annotation)
                }
                None => Some(TypeExpr::Named {
                    name: "<object>".into(),
                    span: token.span,
                }),
            };
            params.push(MethodParam {
                id: AstNodeId::child(node.id, 2, &name),
                name,
                specializer,
                span: token.span,
            });
        }
        params
    }

    fn lower_block(&mut self, node: &CstNode) -> Block {
        let mut statements = Vec::new();
        let mut result = None;

        for child in &node.children {
            let CstElement::Node(child_node) = child else {
                continue;
            };
            match child_node.kind {
                CstKind::LetStmt => {
                    statements.push(Statement::Let(Box::new(self.lower_let(child_node))));
                }
                CstKind::LocalStmt => {
                    statements.push(Statement::Local(self.lower_local(child_node)));
                }
                CstKind::ExprStmt => {
                    let expr = child_node.children.iter().find_map(|child| match child {
                        CstElement::Node(expr) => Some(expr),
                        CstElement::Token(_) => None,
                    });
                    let expr = match expr {
                        Some(expr) => self.lower_expr(expr),
                        None => Expr::Error {
                            id: self.ast_id(child_node),
                            span: child_node.span,
                        },
                    };
                    statements.push(Statement::Expr(expr));
                }
                _ => result = Some(self.lower_expr(child_node)),
            }
        }

        // As in Dylan, `;` separates a body's expressions: a body whose last
        // expression is followed by one still produces its values.
        if result.is_none()
            && let Some(Statement::Expr(_)) = statements.last()
            && let Some(Statement::Expr(last)) = statements.pop()
        {
            result = Some(last);
        }

        // As in an `if` without `else`, a body with no expression to end it,
        // empty or ending in a `let`, produces no values.
        let result = result.unwrap_or_else(|| Expr::Call {
            id: self.ast_id(node),
            callee: KERNEL_VALUES.into(),
            args: Vec::new(),
            keywords: Vec::new(),
            span: node.span,
        });

        Block {
            id: self.ast_id(node),
            statements,
            result,
            span: node.span,
        }
    }

    fn lower_let(&mut self, node: &CstNode) -> Let {
        let pattern = self.lower_let_pattern(node);
        let name = let_pattern_name(&pattern);
        let definition = let_pattern_definition(&pattern);
        let mut value = None;

        for child in &node.children {
            if let CstElement::Node(child_node) = child
                && !child_node.kind.is_role()
            {
                value = Some(self.lower_expr(child_node));
            }
        }

        Let {
            id: self.ast_id(node),
            definition,
            name,
            type_annotation: let_pattern_scalar_annotation(&pattern),
            pattern,
            value: value.unwrap_or(Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            }),
            span: node.span,
        }
    }

    fn lower_let_pattern(&self, node: &CstNode) -> LetPattern {
        let tokens = self.node_token_indices(node);
        let Some(let_position) = tokens
            .iter()
            .position(|index| self.tree.tokens[*index].kind == TokenKind::Let)
        else {
            return LetPattern::Name(LetBinding {
                definition: self.definition(DefinitionKind::Local, "", ""),
                name: String::new(),
                type_annotation: None,
                span: node.span,
            });
        };
        let Some(first_index) = tokens.get(let_position + 1).copied() else {
            return LetPattern::Name(LetBinding {
                definition: self.definition(DefinitionKind::Local, "", ""),
                name: String::new(),
                type_annotation: None,
                span: node.span,
            });
        };
        if self.tree.tokens[first_index].kind != TokenKind::LParen {
            let name = self.tree.tokens[first_index]
                .text(&self.tree.source)
                .to_string();
            let type_annotation = tokens
                .get(let_position + 2)
                .filter(|token| self.tree.tokens[**token].kind == TokenKind::DoubleColon)
                .and_then(|token| self.type_annotation_after(node, *token));
            return LetPattern::Name(LetBinding {
                definition: self.definition(DefinitionKind::Local, &name, ""),
                name,
                type_annotation,
                span: self.tree.tokens[first_index].span,
            });
        }

        let mut bindings = Vec::new();
        let mut index = let_position + 2;
        while index < tokens.len() {
            let token_index = tokens[index];
            let token = self.tree.tokens[token_index];
            match token.kind {
                TokenKind::Ident => {
                    let name = token.text(&self.tree.source).to_string();
                    let type_annotation = if tokens.get(index + 1).is_some_and(|token| {
                        self.tree.tokens[*token].kind == TokenKind::DoubleColon
                    }) {
                        let parsed = self.type_annotation_from_tokens(&tokens, index + 2);
                        if let Some((annotation, next)) = parsed {
                            index = next;
                            Some(annotation)
                        } else {
                            index += 1;
                            None
                        }
                    } else {
                        index += 1;
                        None
                    };
                    let binding_index = bindings.len();
                    bindings.push(LetBinding {
                        definition: self.definition(
                            DefinitionKind::Local,
                            &name,
                            &format!("tuple-let:{}:{binding_index}", node.id.raw()),
                        ),
                        name,
                        type_annotation,
                        span: token.span,
                    });
                    while index < tokens.len()
                        && !matches!(
                            self.tree.tokens[tokens[index]].kind,
                            TokenKind::Comma | TokenKind::RParen | TokenKind::Equal
                        )
                    {
                        index += 1;
                    }
                }
                TokenKind::RParen | TokenKind::Equal | TokenKind::DoubleColon => break,
                _ => {
                    index += 1;
                }
            }
        }

        LetPattern::Tuple {
            bindings,
            span: node.span,
        }
    }

    fn lower_expr(&mut self, node: &CstNode) -> Expr {
        match node.kind {
            CstKind::NumberExpr => self.lower_number(node),
            CstKind::BoolExpr => self.lower_bool(node),
            CstKind::StringExpr => self.lower_string(node),
            CstKind::CharacterExpr => self.lower_character(node),
            CstKind::SymbolExpr => self.lower_symbol(node),
            CstKind::KeywordExpr => self.lower_keyword_value(node),
            CstKind::VectorExpr => self.lower_vector(node),
            CstKind::ListExpr => self.lower_list(node),
            CstKind::MethodExpr => self.lower_method_expr(node),
            CstKind::NameExpr => self.lower_name(node),
            CstKind::TypeExpr => self.lower_class_name(node),
            CstKind::CallExpr => self.lower_call(node),
            CstKind::SlotExpr => self.lower_slot_read(node),
            CstKind::IndexExpr => self.lower_index(node),
            CstKind::ValueCallExpr => self.lower_value_call(node),
            CstKind::SlotAssignExpr => self.lower_slot_assign(node),
            CstKind::UnaryExpr => self.lower_unary(node),
            CstKind::BinaryExpr => self.lower_binary(node),
            CstKind::IfExpr => self.lower_if(node),
            CstKind::UnlessExpr => self.lower_unless(node),
            CstKind::CaseExpr => self.lower_case(node),
            CstKind::SelectExpr => self.lower_select(node),
            CstKind::HandleExpr => self.lower_handle(node),
            // `begin body end` is `block () body end`: a scope, no exit and
            // no cleanup.
            CstKind::BlockExpr | CstKind::BeginExpr => self.lower_block_expr(node),
            CstKind::WhileExpr => self.lower_loop(node, LoopKind::While),
            CstKind::UntilExpr => self.lower_loop(node, LoopKind::Until),
            CstKind::ForExpr => self.lower_for(node),
            _ => Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
        }
    }

    /// Lowers `local method name (…) … end, …;`: each method as an
    /// anonymous method bound to its name.
    fn lower_local(&mut self, node: &CstNode) -> Vec<LocalMethod> {
        node.child_nodes(CstKind::LocalMethod)
            .map(|method| {
                let name_node = method.child_nodes(CstKind::ValueDefinitionName).next();
                let (name, span) = name_node.map_or_else(
                    || (String::new(), method.span),
                    |name| {
                        (
                            self.tree.source[name.span.start..name.span.end].to_string(),
                            name.span,
                        )
                    },
                );
                LocalMethod {
                    definition: self.definition(DefinitionKind::Local, &name, ""),
                    function: self.lower_method_expr(method),
                    name,
                    span,
                }
            })
            .collect()
    }

    fn lower_method_expr(&mut self, node: &CstNode) -> Expr {
        let mut params = Vec::new();
        let mut rest = None;
        let mut return_type = None;
        let mut saw_result_arrow = false;
        let mut body = None;

        for child in &node.children {
            match child {
                CstElement::Token(index)
                    if self.tree.tokens[*index].kind == TokenKind::Arrow && !saw_result_arrow =>
                {
                    // The first arrow introduces the result annotation; any
                    // later one belongs to a callable type within it.
                    saw_result_arrow = true;
                    return_type = self.result_annotation_after(node, *index);
                    self.report_rest_results(node, *index);
                }
                CstElement::Node(child_node) if child_node.kind == CstKind::ParameterList => {
                    params = self.lower_function_params(child_node);
                    rest = self.lower_rest_param(child_node);
                    // Anonymous functions take no keywords yet; a defined
                    // function can be passed as a value instead.
                    for keyword in child_node.child_nodes(CstKind::KeywordParameter) {
                        self.diagnostics.push(Diagnostic::error(
                            keyword.span,
                            DiagnosticCode::AstAnonymousKeywordParameter,
                        ));
                    }
                }
                CstElement::Node(child_node) if child_node.kind == CstKind::Body => {
                    body = Some(self.lower_block(child_node));
                }
                _ => {}
            }
        }

        let body = body.unwrap_or_else(|| Block {
            id: self.ast_id(node),
            statements: Vec::new(),
            result: Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
            span: node.span,
        });

        Expr::Function {
            id: self.ast_id(node),
            params,
            rest: rest.map(Box::new),
            return_type,
            body: Box::new(body),
            span: node.span,
        }
    }

    fn lower_unary(&mut self, node: &CstNode) -> Expr {
        let Some(child) = node.children.iter().find_map(|child| match child {
            CstElement::Node(child) => Some(child),
            CstElement::Token(_) => None,
        }) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        let operator = node.children.iter().find_map(|child| match child {
            CstElement::Token(index) => Some(self.tree.tokens[*index].kind),
            CstElement::Node(_) => None,
        });
        if operator == Some(TokenKind::Tilde) {
            let operand = self.lower_expr(child);
            return self.negation(node, operand);
        }
        if child.kind == CstKind::NumberExpr {
            return self.lower_negative_number(node, child);
        }
        Expr::UnaryMinus {
            id: self.ast_id(node),
            expr: Box::new(self.lower_expr(child)),
            span: node.span,
        }
    }

    /// `~test`, Dylan's logical negation: `if (test) #f else #t end`, so
    /// it takes the `<boolean>` an `if` test takes. `a ~= b` and `a ~== b`
    /// negate `a = b` and `a == b` the same way.
    fn negation(&self, node: &CstNode, test: Expr) -> Expr {
        negation(self.ast_id(node), test, node.span)
    }

    fn lower_negative_number(&mut self, unary: &CstNode, number: &CstNode) -> Expr {
        let Some((_, text)) = self.first_token_text(number, TokenKind::Number) else {
            return Expr::Error {
                id: self.ast_id(unary),
                span: unary.span,
            };
        };
        if let Some((digits, suffix)) = split_number_suffix(text) {
            return self.lower_number32(unary, unary.span, digits, suffix, true);
        }
        if is_float_literal_text(text) {
            return self.lower_float_literal(unary, unary.span, text, true);
        }
        const I64_MIN_MAGNITUDE: u64 = 1_u64 << 63;
        let value = match text.parse::<u64>() {
            Ok(I64_MIN_MAGNITUDE) => i64::MIN,
            Ok(magnitude) if magnitude <= i64::MAX as u64 => -(magnitude as i64),
            _ => {
                self.diagnostics.push(Diagnostic::error(
                    unary.span,
                    DiagnosticCode::AstIntegerLiteralOutOfRange,
                ));
                return Expr::Error {
                    id: self.ast_id(unary),
                    span: unary.span,
                };
            }
        };
        Expr::Number {
            id: self.ast_id(unary),
            value,
            span: unary.span,
        }
    }

    fn lower_bool(&mut self, node: &CstNode) -> Expr {
        let Some((span, text)) = self.first_token_text(node, TokenKind::Bool) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::Bool {
            id: self.ast_id(node),
            value: text == "#t",
            span,
        }
    }

    fn lower_number(&mut self, node: &CstNode) -> Expr {
        let Some((span, text)) = self.first_token_text(node, TokenKind::Number) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        if let Some((digits, suffix)) = split_number_suffix(text) {
            return self.lower_number32(node, span, digits, suffix, false);
        }
        if is_float_literal_text(text) {
            return self.lower_float_literal(node, span, text, false);
        }
        match text.parse::<i64>() {
            Ok(value) => Expr::Number {
                id: self.ast_id(node),
                value,
                span,
            },
            Err(_) => {
                self.diagnostics.push(Diagnostic::error(
                    span,
                    DiagnosticCode::AstIntegerLiteralOutOfRange,
                ));
                Expr::Error {
                    id: self.ast_id(node),
                    span,
                }
            }
        }
    }

    fn lower_float_literal(
        &mut self,
        node: &CstNode,
        span: Span,
        text: &str,
        negate: bool,
    ) -> Expr {
        match text.parse::<f64>() {
            Ok(value) if value.is_finite() => Expr::Float {
                id: self.ast_id(node),
                value: FloatBits::from_f64(if negate { -value } else { value }),
                span,
            },
            _ => {
                self.diagnostics.push(Diagnostic::error(
                    span,
                    DiagnosticCode::AstFloatLiteralOutOfRange,
                ));
                Expr::Error {
                    id: self.ast_id(node),
                    span,
                }
            }
        }
    }

    /// Lowers a literal with a 32-bit type suffix; `digits` is the literal
    /// without its suffix and `negate` applies a leading `-`.
    fn lower_number32(
        &mut self,
        node: &CstNode,
        span: Span,
        digits: &str,
        suffix: &str,
        negate: bool,
    ) -> Expr {
        let value = if suffix == "f32" {
            match digits.parse::<f32>() {
                Ok(value) if value.is_finite() => {
                    Some(Number32::F32(SingleFloatBits::from_f32(if negate {
                        -value
                    } else {
                        value
                    })))
                }
                _ => {
                    self.diagnostics.push(Diagnostic::error(
                        span,
                        DiagnosticCode::AstFloatLiteralOutOfRange,
                    ));
                    None
                }
            }
        } else if is_float_literal_text(digits) {
            self.diagnostics.push(
                Diagnostic::error(span, DiagnosticCode::AstLiteralSuffixMismatch)
                    .with_arg(DiagnosticArg::text("suffix", suffix)),
            );
            None
        } else {
            let value = digits
                .parse::<u64>()
                .ok()
                .map(|magnitude| {
                    let magnitude = i128::from(magnitude);
                    if negate { -magnitude } else { magnitude }
                })
                .and_then(|value| match suffix {
                    "i32" => i32::try_from(value).ok().map(Number32::I32),
                    _ => u32::try_from(value).ok().map(Number32::U32),
                });
            if value.is_none() {
                self.diagnostics.push(Diagnostic::error(
                    span,
                    DiagnosticCode::AstIntegerLiteralOutOfRange,
                ));
            }
            value
        };
        match value {
            Some(value) => Expr::Number32 {
                id: self.ast_id(node),
                value,
                span,
            },
            None => Expr::Error {
                id: self.ast_id(node),
                span,
            },
        }
    }

    /// Lowers a string literal, which as in Dylan may be several adjacent
    /// pieces, `"ab" "cd"`, joined into one.
    fn lower_string(&mut self, node: &CstNode) -> Expr {
        let pieces = self.token_texts(node, TokenKind::String);
        let (Some((first, _)), Some((last, _))) = (pieces.first(), pieces.last()) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        let span = first.cover(*last);
        let mut value = String::new();
        for (piece_span, text) in pieces {
            let Some(piece) = decode_string_literal(text) else {
                self.diagnostics.push(Diagnostic::error(
                    piece_span,
                    DiagnosticCode::AstMalformedStringLiteral,
                ));
                return Expr::Error {
                    id: self.ast_id(node),
                    span,
                };
            };
            value.push_str(&piece);
        }
        Expr::String {
            id: self.ast_id(node),
            value,
            span,
        }
    }

    fn lower_character(&mut self, node: &CstNode) -> Expr {
        let Some((span, text)) = self.first_token_text(node, TokenKind::Character) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        match decode_character_literal(text) {
            Some(value) => Expr::Character {
                id: self.ast_id(node),
                value,
                span,
            },
            None => {
                self.diagnostics.push(Diagnostic::error(
                    span,
                    DiagnosticCode::AstMalformedCharacterLiteral,
                ));
                Expr::Error {
                    id: self.ast_id(node),
                    span,
                }
            }
        }
    }

    fn lower_symbol(&mut self, node: &CstNode) -> Expr {
        // `#"…"` names a symbol with a string literal's text.
        if let Some((span, text)) = self.first_token_text(node, TokenKind::Symbol)
            && text[1..].starts_with('"')
        {
            let Some(name) = decode_string_literal(&text[1..]) else {
                self.diagnostics.push(Diagnostic::error(
                    span,
                    DiagnosticCode::AstMalformedStringLiteral,
                ));
                return Expr::Error {
                    id: self.ast_id(node),
                    span,
                };
            };
            return Expr::Symbol {
                id: self.ast_id(node),
                name,
                span,
            };
        }
        let symbol = self
            .first_token_text(node, TokenKind::Symbol)
            .map(|(span, text)| (span, text[1..].to_string()))
            .or_else(|| {
                self.first_token_text(node, TokenKind::Ident)
                    .map(|(span, text)| (span, text.to_string()))
            });
        let Some((span, name)) = symbol else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::Symbol {
            id: self.ast_id(node),
            name,
            span,
        }
    }

    fn lower_keyword_value(&self, node: &CstNode) -> Expr {
        let symbol = self
            .first_token_text(node, TokenKind::Keyword)
            .map(|(span, text)| (span, text[2..].to_string()))
            .or_else(|| {
                self.first_token_text(node, TokenKind::Ident)
                    .map(|(span, text)| (span, text.to_string()))
            });
        let Some((span, name)) = symbol else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::Symbol {
            id: self.ast_id(node),
            name,
            span,
        }
    }

    fn lower_vector(&mut self, node: &CstNode) -> Expr {
        let elements = node
            .children
            .iter()
            .filter_map(|child| match child {
                CstElement::Node(expr) => Some(self.lower_expr(expr)),
                CstElement::Token(_) => None,
            })
            .collect();
        Expr::Vector {
            id: self.ast_id(node),
            elements,
            span: node.span,
        }
    }

    /// `#(a, b)`, a call of the kernel's `list` ([`KERNEL_LIST`]), which
    /// no binding or definition of the program can shadow.
    fn lower_list(&mut self, node: &CstNode) -> Expr {
        let args = node
            .children
            .iter()
            .filter_map(|child| match child {
                CstElement::Node(expr) => Some(self.lower_expr(expr)),
                CstElement::Token(_) => None,
            })
            .collect();
        Expr::Call {
            id: self.ast_id(node),
            callee: String::from(KERNEL_LIST),
            args,
            keywords: Vec::new(),
            span: node.span,
        }
    }

    fn lower_name(&mut self, node: &CstNode) -> Expr {
        // `\+` names the function of the operator after the backslash.
        if let Some(name) = self.escaped_operator_name(node) {
            return Expr::Name {
                id: self.ast_id(node),
                name,
                span: node.span,
            };
        }
        let Some((span, text)) = self.first_token_text(node, TokenKind::Ident) else {
            self.diagnostics.push(Diagnostic::error(
                node.span,
                DiagnosticCode::SyntaxExpectedExpression,
            ));
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::Name {
            id: self.ast_id(node),
            name: text.to_string(),
            span,
        }
    }

    fn lower_class_name(&self, node: &CstNode) -> Expr {
        let Some((span, text)) = self.first_token_text(node, TokenKind::TypeName) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::ClassName {
            id: self.ast_id(node),
            class_name: text.to_string(),
            span,
        }
    }

    fn lower_call(&mut self, node: &CstNode) -> Expr {
        let Some((name_span, text)) = self.first_token_text(node, TokenKind::Ident) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        // `limited(<integer>, min: 0)` writes a type, whose value is a type
        // object. Every other call, `make`, `as`, `instance?` and `signal`
        // included, is a call of its name, which sem resolves: the
        // program's bindings and definitions come before the kernel's.
        if text == "limited"
            && let Some(target) = self.type_expr_from_node(node)
        {
            return Expr::TypeLiteral {
                id: self.ast_id(node),
                target,
                span: node.span,
            };
        }
        let (args, keywords) = self.lower_arguments(node);
        Expr::Call {
            id: self.ast_id(node),
            callee: text.to_string(),
            args,
            keywords,
            span: node.span.cover(name_span),
        }
    }

    /// Lowers a call of an operand's value, `f(1)(2)`.
    fn lower_value_call(&mut self, node: &CstNode) -> Expr {
        let Some(callee) = node.children.iter().find_map(|child| match child {
            CstElement::Node(expr) if expr.kind != CstKind::ArgList && !expr.kind.is_role() => {
                Some(expr)
            }
            _ => None,
        }) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        let callee = self.lower_expr(callee);
        let (args, keywords) = self.lower_arguments(node);
        Expr::ValueCall {
            id: self.ast_id(node),
            callee: Box::new(callee),
            args,
            keywords,
            span: node.span,
        }
    }

    /// The positional and keyword arguments of the call `node`.
    fn lower_arguments(&mut self, node: &CstNode) -> (Vec<Expr>, Vec<KeywordArg>) {
        let mut args = Vec::new();
        let mut keywords = Vec::new();
        for arg_list in node.child_nodes(CstKind::ArgList) {
            for child in &arg_list.children {
                if let CstElement::Node(expr) = child {
                    if matches!(expr.kind, CstKind::KeywordArg) {
                        keywords.push(self.lower_keyword_arg(expr));
                    } else {
                        args.push(self.lower_expr(expr));
                    }
                }
            }
        }
        (args, keywords)
    }

    /// Lowers `collection[key]` to Dylan's `element(collection, key)`.
    fn lower_index(&mut self, node: &CstNode) -> Expr {
        let mut operands = node.children.iter().filter_map(|child| match child {
            CstElement::Node(expr) if !expr.kind.is_role() => Some(expr),
            _ => None,
        });
        let (Some(collection), Some(key)) = (operands.next(), operands.next()) else {
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::Call {
            id: self.ast_id(node),
            callee: String::from(KERNEL_ELEMENT),
            args: vec![self.lower_expr(collection), self.lower_expr(key)],
            keywords: Vec::new(),
            span: node.span,
        }
    }

    /// The type an expression node writes where `as` and `instance?` take
    /// one: a type name, or a `limited(<base>, keyword: bound, ...)` call.
    fn type_expr_from_node(&mut self, node: &CstNode) -> Option<TypeExpr> {
        match node.kind {
            CstKind::TypeExpr => {
                let (span, name) = self.first_token_text(node, TokenKind::TypeName)?;
                Some(TypeExpr::Named {
                    name: name.to_string(),
                    span,
                })
            }
            CstKind::CallExpr => {
                let (_, callee) = self.first_token_text(node, TokenKind::Ident)?;
                if callee != "limited" {
                    return None;
                }
                let args = regular_arg_nodes(node);
                let [base] = args.as_slice() else {
                    return None;
                };
                let base = self.type_expr_from_node(base)?;
                let options = node
                    .child_nodes(CstKind::ArgList)
                    .flat_map(|list| list.child_nodes(CstKind::KeywordArg))
                    .map(|keyword| {
                        let arg = self.lower_keyword_arg(keyword);
                        let value_span = arg.value.span();
                        TypeOption {
                            keyword: arg.name,
                            text: self.tree.source[value_span.start..value_span.end].to_string(),
                            value: match arg.value {
                                Expr::Number { value, .. } => Some(value),
                                _ => None,
                            },
                            span: arg.span,
                        }
                    })
                    .collect();
                Some(TypeExpr::Limited(LimitedTypeExpr {
                    base: Box::new(base),
                    options,
                    span: node.span,
                }))
            }
            _ => None,
        }
    }

    fn lower_keyword_arg(&mut self, node: &CstNode) -> KeywordArg {
        let keyword_node = node
            .child_nodes(CstKind::ArgumentKeyword)
            .next()
            .unwrap_or(node);
        // `end` is reserved, but names a keyword argument as any name does:
        // `copy-sequence(s, end: q)`.
        let Some((name_span, name)) = self
            .first_token_text(keyword_node, TokenKind::Ident)
            .or_else(|| self.first_token_text(keyword_node, TokenKind::End))
        else {
            return KeywordArg {
                id: self.ast_id(node),
                name: String::new(),
                value: Expr::Error {
                    id: self.ast_id(node),
                    span: node.span,
                },
                span: node.span,
            };
        };
        let value = node
            .children
            .iter()
            .find_map(|child| match child {
                CstElement::Node(expr) if !expr.kind.is_role() => Some(self.lower_expr(expr)),
                _ => None,
            })
            .unwrap_or(Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            });
        KeywordArg {
            id: self.ast_id(node),
            name: name.to_string(),
            value,
            span: node.span.cover(name_span),
        }
    }

    fn lower_slot_read(&mut self, node: &CstNode) -> Expr {
        let receiver = node.children.iter().find_map(|child| match child {
            CstElement::Node(expr) if !expr.kind.is_role() => Some(self.lower_expr(expr)),
            _ => None,
        });
        let slot = node.children.iter().rev().find_map(|child| match child {
            CstElement::Token(index) if self.tree.tokens[*index].kind == TokenKind::Ident => {
                Some(self.tree.tokens[*index].text(&self.tree.source).to_string())
            }
            _ => None,
        });
        Expr::SlotRead {
            id: self.ast_id(node),
            receiver: Box::new(receiver.unwrap_or(Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            })),
            slot: slot.unwrap_or_default(),
            span: node.span,
        }
    }

    fn lower_slot_assign(&mut self, node: &CstNode) -> Expr {
        let mut child_nodes = node.children.iter().filter_map(|child| match child {
            CstElement::Node(expr) => Some(expr),
            CstElement::Token(_) => None,
        });
        let target = child_nodes
            .next()
            .map(|expr| self.lower_expr(expr))
            .unwrap_or(Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            });
        let value = child_nodes
            .next()
            .map(|expr| self.lower_expr(expr))
            .unwrap_or(Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            });
        if let Expr::Name {
            name,
            span: name_span,
            ..
        } = target
        {
            return Expr::Assign {
                id: self.ast_id(node),
                name,
                name_span,
                value: Box::new(value),
                span: node.span,
            };
        }
        // `collection[key] := value` is Dylan's
        // `element-setter(value, collection, key)`.
        if let Expr::Call {
            callee,
            args,
            keywords,
            ..
        } = &target
            && callee == KERNEL_ELEMENT
            && keywords.is_empty()
            && matches!(
                node.children.first(),
                Some(CstElement::Node(target)) if target.kind == CstKind::IndexExpr
            )
        {
            let mut args = args.clone();
            args.insert(0, value);
            return Expr::Call {
                id: self.ast_id(node),
                callee: String::from(KERNEL_ELEMENT_SETTER),
                args,
                keywords: Vec::new(),
                span: node.span,
            };
        }
        let Expr::SlotRead { receiver, slot, .. } = target else {
            self.diagnostics.push(Diagnostic::error(
                node.span,
                DiagnosticCode::AstInvalidSlotAssignment,
            ));
            return Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            };
        };
        Expr::SlotAssign {
            id: self.ast_id(node),
            receiver,
            slot,
            value: Box::new(value),
            span: node.span,
        }
    }

    fn lower_binary(&mut self, node: &CstNode) -> Expr {
        let mut exprs = Vec::new();
        for child in &node.children {
            if let CstElement::Node(expr) = child {
                exprs.push(self.lower_expr(expr));
            }
        }
        let mut exprs = exprs.into_iter();
        let fallback = || Expr::Error {
            id: self.ast_id(node),
            span: node.span,
        };
        let lhs = exprs.next().unwrap_or_else(fallback);
        let rhs = exprs.next().unwrap_or_else(fallback);
        let op = node.children.iter().find_map(|child| match child {
            CstElement::Token(index) => Some(self.tree.tokens[*index].kind),
            _ => None,
        });

        // `a & b` is `if (a) b else #f end`, and `a | b` answers `a`'s
        // value when it is true, else `b`'s: each evaluates its right
        // operand only when it must, and it sees what the left one
        // established, as an arm sees what its test did.
        let constant = |this: &Self, value: bool| Block {
            id: this.ast_id(node),
            statements: Vec::new(),
            result: Expr::Bool {
                id: this.ast_id(node),
                value,
                span: node.span,
            },
            span: node.span,
        };
        let operand = |this: &Self, expr: Expr| Block {
            id: this.ast_id(node),
            statements: Vec::new(),
            span: expr.span(),
            result: expr,
        };
        match op {
            Some(TokenKind::Ampersand) => {
                let body = operand(self, rhs);
                return Expr::If {
                    id: self.ast_id(node),
                    arms: vec![CondArm {
                        span: node.span,
                        test: lhs,
                        body,
                    }],
                    else_body: Some(Box::new(constant(self, false))),
                    span: node.span,
                };
            }
            Some(TokenKind::Bar) => {
                return Expr::Or {
                    id: self.ast_id(node),
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    span: node.span,
                };
            }
            _ => {}
        }
        match op {
            Some(TokenKind::Plus) => Expr::Binary {
                id: self.ast_id(node),
                op: BinaryOp::Add,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Minus) => Expr::Binary {
                id: self.ast_id(node),
                op: BinaryOp::Sub,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Star) => Expr::Binary {
                id: self.ast_id(node),
                op: BinaryOp::Mul,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Slash) => Expr::Binary {
                id: self.ast_id(node),
                op: BinaryOp::Div,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(
                op @ (TokenKind::PlusPercent | TokenKind::MinusPercent | TokenKind::StarPercent),
            ) => Expr::Binary {
                id: self.ast_id(node),
                op: match op {
                    TokenKind::PlusPercent => BinaryOp::WrappingAdd,
                    TokenKind::MinusPercent => BinaryOp::WrappingSub,
                    _ => BinaryOp::WrappingMul,
                },
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Caret) => Expr::Binary {
                id: self.ast_id(node),
                op: BinaryOp::Pow,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Equal) => Expr::Compare {
                id: self.ast_id(node),
                op: CompareOp::Eq,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::TildeEqual) => {
                let equal = Expr::Compare {
                    id: self.ast_id(node),
                    op: CompareOp::Eq,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    span: node.span,
                };
                self.negation(node, equal)
            }
            Some(TokenKind::TildeEqualEqual) => {
                let identical = Expr::Identical {
                    id: self.ast_id(node),
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    span: node.span,
                };
                self.negation(node, identical)
            }
            Some(TokenKind::EqualEqual) => Expr::Identical {
                id: self.ast_id(node),
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Less) => Expr::Compare {
                id: self.ast_id(node),
                op: CompareOp::Lt,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::LessEqual) => Expr::Compare {
                id: self.ast_id(node),
                op: CompareOp::Le,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::Greater) => Expr::Compare {
                id: self.ast_id(node),
                op: CompareOp::Gt,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            Some(TokenKind::GreaterEqual) => Expr::Compare {
                id: self.ast_id(node),
                op: CompareOp::Ge,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span: node.span,
            },
            _ => Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
        }
    }

    fn lower_if(&mut self, node: &CstNode) -> Expr {
        let mut arms = vec![self.lower_cond_arm(node, node.span.start)];
        let mut else_body = None;
        for child in node.child_nodes(CstKind::ElseifClause) {
            arms.push(self.lower_cond_arm(child, child.span.start));
        }
        if let Some(clause) = node.child_nodes(CstKind::ElseClause).next() {
            else_body = Some(Box::new(self.lower_clause_body(clause)));
        }
        Expr::If {
            id: self.ast_id(node),
            arms,
            else_body,
            span: node.span,
        }
    }

    fn lower_unless(&mut self, node: &CstNode) -> Expr {
        let CondArm { test, body, .. } = self.lower_cond_arm(node, node.span.start);
        Expr::Unless {
            id: self.ast_id(node),
            condition: Box::new(test),
            body: Box::new(body),
            span: node.span,
        }
    }

    fn lower_case(&mut self, node: &CstNode) -> Expr {
        let arms = node
            .child_nodes(CstKind::CaseClause)
            .map(|clause| self.lower_cond_arm(clause, clause.span.start))
            .collect();
        let otherwise = node
            .child_nodes(CstKind::OtherwiseClause)
            .next()
            .map(|clause| Box::new(self.lower_clause_body(clause)));
        Expr::Case {
            id: self.ast_id(node),
            arms,
            otherwise,
            span: node.span,
        }
    }

    fn lower_select(&mut self, node: &CstNode) -> Expr {
        let mut target = None;
        let mut test = None;
        let mut arms = Vec::new();
        let mut otherwise = None;
        for child in &node.children {
            let CstElement::Node(child) = child else {
                continue;
            };
            match child.kind {
                CstKind::SelectTest => {
                    test = child
                        .children
                        .iter()
                        .find_map(|element| match element {
                            CstElement::Node(expr) if !expr.kind.is_role() => Some(expr),
                            _ => None,
                        })
                        .map(|expr| Box::new(self.lower_expr(expr)));
                }
                CstKind::SelectClause => arms.push(self.lower_select_arm(child)),
                CstKind::OtherwiseClause => {
                    otherwise = Some(Box::new(self.lower_clause_body(child)));
                }
                kind if kind.is_role() => {}
                _ if target.is_none() => target = Some(self.lower_expr(child)),
                _ => {}
            }
        }
        Expr::Select {
            id: self.ast_id(node),
            target: Box::new(target.unwrap_or_else(|| Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            })),
            test,
            arms,
            otherwise,
            span: node.span,
        }
    }

    fn lower_select_arm(&mut self, node: &CstNode) -> SelectArm {
        let mut keys = Vec::new();
        let mut body = None;
        for child in &node.children {
            let CstElement::Node(child) = child else {
                continue;
            };
            match child.kind {
                CstKind::Body => body = Some(self.lower_block(child)),
                kind if kind.is_role() => {}
                _ => keys.push(self.lower_expr(child)),
            }
        }
        let body = body.unwrap_or_else(|| self.missing_block(node));
        SelectArm {
            keys,
            span: Span::new(node.span.start, body.span.end.max(node.span.start)),
            body,
        }
    }

    /// Lowers the test and body written directly under `node`, an arm that
    /// starts at byte `start`.
    fn lower_cond_arm(&mut self, node: &CstNode, start: usize) -> CondArm {
        let mut test = None;
        let mut body = None;
        for child in &node.children {
            let CstElement::Node(child) = child else {
                continue;
            };
            match child.kind {
                CstKind::Body => {
                    body = Some(self.lower_block(child));
                    break;
                }
                kind if kind.is_role() => {}
                _ if test.is_none() => test = Some(self.lower_expr(child)),
                _ => {}
            }
        }
        let test = test.unwrap_or_else(|| Expr::Error {
            id: self.ast_id(node),
            span: node.span,
        });
        let body = body.unwrap_or_else(|| self.missing_block(node));
        let span = Span::new(start, body.span.end.max(test.span().end));
        CondArm { test, body, span }
    }

    /// Lowers the body of an `else` or `otherwise` clause.
    fn lower_clause_body(&mut self, clause: &CstNode) -> Block {
        match clause.child_nodes(CstKind::Body).next() {
            Some(body) => self.lower_block(body),
            None => self.missing_block(clause),
        }
    }

    fn missing_block(&self, node: &CstNode) -> Block {
        Block {
            id: self.ast_id(node),
            statements: Vec::new(),
            result: Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
            span: node.span,
        }
    }

    fn lower_handle(&mut self, node: &CstNode) -> Expr {
        let mut body = None;
        let mut restart = None;
        for child in &node.children {
            let CstElement::Node(child_node) = child else {
                continue;
            };
            if child_node.kind == CstKind::RestartClause {
                restart = Some(self.lower_restart(child_node));
            } else if child_node.kind == CstKind::Body {
                body = Some(self.lower_body_expr(child_node));
            }
        }
        Expr::Handle {
            id: self.ast_id(node),
            body: Box::new(body.unwrap_or(Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            })),
            restart: restart.unwrap_or_else(|| Restart {
                id: self.ast_id(node),
                condition_name: None,
                condition_span: node.span,
                class_name: String::new(),
                guard: None,
                body: Box::new(Expr::Error {
                    id: self.ast_id(node),
                    span: node.span,
                }),
                span: node.span,
            }),
            span: node.span,
        }
    }

    fn lower_loop(&mut self, node: &CstNode, kind: LoopKind) -> Expr {
        let mut test = None;
        let mut body = None;
        for child in &node.children {
            let CstElement::Node(child_node) = child else {
                continue;
            };
            if child_node.kind == CstKind::Body {
                body = Some(self.lower_block(child_node));
            } else if test.is_none() {
                test = Some(self.lower_expr(child_node));
            }
        }
        let test = test.unwrap_or_else(|| Expr::Error {
            id: self.ast_id(node),
            span: node.span,
        });
        let body = body.unwrap_or_else(|| Block {
            id: self.ast_id(node),
            statements: Vec::new(),
            result: Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
            span: node.span,
        });
        Expr::Loop {
            id: self.ast_id(node),
            kind,
            test: Box::new(test),
            body: Box::new(body),
            span: node.span,
        }
    }

    fn lower_for(&mut self, node: &CstNode) -> Expr {
        let error = |lowering: &Self| Expr::Error {
            id: lowering.ast_id(node),
            span: node.span,
        };
        let mut clauses = Vec::new();
        let mut body = None;
        for child in &node.children {
            let CstElement::Node(child_node) = child else {
                continue;
            };
            match child_node.kind {
                CstKind::NumericForClause => match self.lower_numeric_for(child_node) {
                    Some(clause) => clauses.push(ForClause::Numeric(clause)),
                    None => return error(self),
                },
                CstKind::CollectionForClause => match self.lower_collection_for(child_node) {
                    Some(clause) => clauses.push(ForClause::Collection(clause)),
                    None => return error(self),
                },
                CstKind::Body => body = Some(self.lower_block(child_node)),
                _ => {}
            }
        }
        let Some(body) = body.filter(|_| !clauses.is_empty()) else {
            return error(self);
        };
        Expr::For {
            id: self.ast_id(node),
            clauses,
            body: Box::new(body),
            span: node.span,
        }
    }

    /// Lowers `name in collection`.
    fn lower_collection_for(&mut self, node: &CstNode) -> Option<CollectionFor> {
        let mut binding = None;
        let mut collection = None;
        for child in &node.children {
            match child {
                CstElement::Token(index) => {
                    let token = self.tree.tokens[*index];
                    if token.kind == TokenKind::DoubleColon {
                        if let Some(LetBinding {
                            type_annotation: annotation @ None,
                            ..
                        }) = &mut binding
                        {
                            *annotation = self.type_annotation_after(node, *index);
                        }
                    } else if token.kind == TokenKind::Ident && binding.is_none() {
                        let text = token.text(&self.tree.source);
                        binding = Some(LetBinding {
                            definition: self.definition(DefinitionKind::Local, text, ""),
                            name: text.to_string(),
                            type_annotation: None,
                            span: token.span,
                        });
                    }
                }
                CstElement::Node(expr) if !expr.kind.is_role() && collection.is_none() => {
                    collection = Some(Box::new(self.lower_expr(expr)));
                }
                CstElement::Node(_) => {}
            }
        }
        Some(CollectionFor {
            binding: binding?,
            collection: collection?,
            span: node.span,
        })
    }

    /// Lowers `name from start (to|below|above bound)? (by step)?`. The
    /// words stay direct tokens of the clause, so each expression belongs
    /// to the word before it.
    fn lower_numeric_for(&mut self, node: &CstNode) -> Option<NumericFor> {
        let mut binding = None;
        let mut word = None;
        let (mut start, mut bound, mut step) = (None, None, None);
        for child in &node.children {
            match child {
                CstElement::Token(index) => {
                    let token = self.tree.tokens[*index];
                    if token.kind == TokenKind::DoubleColon {
                        if let Some(LetBinding {
                            type_annotation: annotation @ None,
                            ..
                        }) = &mut binding
                        {
                            *annotation = self.type_annotation_after(node, *index);
                        }
                        continue;
                    }
                    if token.kind != TokenKind::Ident {
                        continue;
                    }
                    let text = token.text(&self.tree.source);
                    if binding.is_none() {
                        binding = Some(LetBinding {
                            definition: self.definition(DefinitionKind::Local, text, ""),
                            name: text.to_string(),
                            type_annotation: None,
                            span: token.span,
                        });
                    } else if matches!(text, "from" | "to" | "below" | "above" | "by") {
                        word = Some(text);
                    }
                }
                CstElement::Node(expr) if !expr.kind.is_role() => {
                    let value = Box::new(self.lower_expr(expr));
                    match word.take() {
                        Some("from") => start = Some(value),
                        Some("to") => bound = Some((ForBound::To, value)),
                        Some("below") => bound = Some((ForBound::Below, value)),
                        Some("above") => bound = Some((ForBound::Above, value)),
                        Some("by") => step = Some(value),
                        _ => {}
                    }
                }
                CstElement::Node(_) => {}
            }
        }
        Some(NumericFor {
            binding: binding?,
            start: start?,
            bound,
            step,
            span: node.span,
        })
    }

    /// Lowers a body that stands as one expression, as a `handle`'s and a
    /// restart's do: the expression itself when the body is only that, and
    /// otherwise a block scoping its `let`s, as `begin … end` would.
    fn lower_body_expr(&mut self, node: &CstNode) -> Expr {
        let block = self.lower_block(node);
        if block.statements.is_empty() {
            return block.result;
        }
        Expr::Block {
            id: self.ast_id(node),
            exit: None,
            span: block.span,
            body: Box::new(block),
            cleanup: None,
        }
    }

    /// Lowers `block (exit) body cleanup cleanup-body exception (e :: <c>)
    /// handler end`.
    ///
    /// Dylan's exception clause is a restart around the body and its
    /// cleanup: a condition of class `<c>` signalled in the body unwinds it,
    /// running the cleanup, and the handler's values are the block's. The
    /// exit procedure is bound around both, so the handler may call it too.
    fn lower_block_expr(&mut self, node: &CstNode) -> Expr {
        let mut body = None;
        let mut cleanup = None;
        let mut exit = None;
        let mut exception = None;
        for child in &node.children {
            let CstElement::Node(child_node) = child else {
                continue;
            };
            match child_node.kind {
                CstKind::BlockExitName => {
                    exit = Some(BlockExit {
                        id: self.ast_id(child_node),
                        name: self.tree.source[child_node.span.start..child_node.span.end]
                            .to_string(),
                        span: child_node.span,
                    });
                }
                CstKind::Body => body = Some(self.lower_block(child_node)),
                CstKind::CleanupClause => {
                    cleanup = child_node
                        .child_nodes(CstKind::Body)
                        .next()
                        .map(|cleanup| self.lower_block(cleanup));
                }
                CstKind::RestartClause => exception = Some(self.lower_restart(child_node)),
                _ => {}
            }
        }
        let body = body.unwrap_or_else(|| Block {
            id: self.ast_id(node),
            statements: Vec::new(),
            result: Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
            span: node.span,
        });
        let Some(restart) = exception else {
            return Expr::Block {
                id: self.ast_id(node),
                exit,
                body: Box::new(body),
                cleanup: cleanup.map(Box::new),
                span: node.span,
            };
        };
        let protected = Expr::Block {
            id: self.ast_id(node),
            exit: None,
            body: Box::new(body),
            cleanup: cleanup.map(Box::new),
            span: node.span,
        };
        let handled = Expr::Handle {
            id: self.ast_id(node),
            body: Box::new(protected),
            restart,
            span: node.span,
        };
        if exit.is_none() {
            return handled;
        }
        Expr::Block {
            id: self.ast_id(node),
            exit,
            body: Box::new(Block {
                id: self.ast_id(node),
                statements: Vec::new(),
                result: handled,
                span: node.span,
            }),
            cleanup: None,
            span: node.span,
        }
    }

    fn lower_restart(&mut self, node: &CstNode) -> Restart {
        let condition = self.first_restart_condition_name(node);
        // A restart binding its condition names the condition's class.
        let class_name = match condition.and_then(|(_, name)| {
            let marker = node.children.iter().find_map(|child| match child {
                CstElement::Token(index)
                    if self.tree.tokens[*index].kind == TokenKind::DoubleColon =>
                {
                    Some(*index)
                }
                _ => None,
            })?;
            Some((name, self.type_annotation_after(node, marker)?))
        }) {
            Some((name, annotation)) => {
                self.class_annotation_name(&annotation, "restart parameter", name)
            }
            None => self
                .first_token_text(node, TokenKind::TypeName)
                .map_or_else(String::new, |(_, text)| text.to_string()),
        };
        let body = match node.child_nodes(CstKind::Body).next() {
            Some(body) => self.lower_body_expr(body),
            None => Expr::Error {
                id: self.ast_id(node),
                span: node.span,
            },
        };
        let guard = node.child_nodes(CstKind::RestartGuard).next().map(|guard| {
            Box::new(
                guard
                    .children
                    .iter()
                    .find_map(|child| match child {
                        CstElement::Node(expr) => Some(self.lower_expr(expr)),
                        CstElement::Token(_) => None,
                    })
                    .unwrap_or(Expr::Error {
                        id: self.ast_id(guard),
                        span: guard.span,
                    }),
            )
        });
        Restart {
            id: self.ast_id(node),
            condition_name: condition.map(|(_, text)| text.to_string()),
            condition_span: condition.map_or(node.span, |(span, _)| span),
            class_name,
            guard,
            body: Box::new(body),
            span: node.span,
        }
    }

    /// Returns the class `annotation` names for the `position` called
    /// `name`, which must name one, or reports a class object or callable
    /// type there and returns an empty name.
    fn class_annotation_name(
        &mut self,
        annotation: &TypeExpr,
        position: &str,
        name: &str,
    ) -> String {
        if let TypeExpr::Named { name, .. } = annotation {
            return name.clone();
        }
        self.diagnostics.push(
            Diagnostic::error(annotation.span(), DiagnosticCode::AstAnnotationNotClass)
                .with_arg(DiagnosticArg::text("position", position))
                .with_arg(DiagnosticArg::text("name", name))
                .with_arg(DiagnosticArg::text("type", annotation.to_string())),
        );
        String::new()
    }

    fn ast_id(&self, node: &CstNode) -> AstNodeId {
        AstNodeId::from_syntax(node.id)
    }

    fn definition(&self, kind: DefinitionKind, name: &str, discriminator: &str) -> DefinitionId {
        DefinitionId::new(self.tree.source_file, kind, name, discriminator)
    }

    /// The operator `\op` names, when `node` is one: the text of the token
    /// after its backslash.
    fn escaped_operator_name(&self, node: &CstNode) -> Option<String> {
        let mut tokens = node.children.iter().filter_map(|child| match child {
            CstElement::Token(index) => Some(self.tree.tokens[*index]),
            CstElement::Node(_) => None,
        });
        let backslash = tokens.next()?;
        if backslash.kind != TokenKind::Backslash {
            return None;
        }
        tokens
            .next()
            .map(|operator| operator.text(&self.tree.source).to_string())
    }

    fn first_token_text(&self, node: &CstNode, kind: TokenKind) -> Option<(Span, &'tree str)> {
        node.children.iter().find_map(|child| match child {
            CstElement::Token(index) if self.tree.tokens[*index].kind == kind => {
                let token = self.tree.tokens[*index];
                Some((token.span, token.text(&self.tree.source)))
            }
            _ => None,
        })
    }

    fn token_texts(&self, node: &CstNode, kind: TokenKind) -> Vec<(Span, &'tree str)> {
        node.children
            .iter()
            .filter_map(|child| match child {
                CstElement::Token(index) if self.tree.tokens[*index].kind == kind => {
                    let token = self.tree.tokens[*index];
                    Some((token.span, token.text(&self.tree.source)))
                }
                _ => None,
            })
            .collect()
    }

    fn has_token(&self, node: &CstNode, kind: TokenKind) -> bool {
        node.children.iter().any(|child| match child {
            CstElement::Token(index) => self.tree.tokens[*index].kind == kind,
            CstElement::Node(_) => false,
        })
    }

    fn node_token_indices(&self, node: &CstNode) -> Vec<usize> {
        node.children
            .iter()
            .filter_map(|child| match child {
                CstElement::Token(index) => Some(*index),
                CstElement::Node(_) => None,
            })
            .collect()
    }

    fn type_annotation_after(&self, node: &CstNode, marker_index: usize) -> Option<TypeExpr> {
        let tokens = self.node_token_indices(node);
        let marker = tokens.iter().position(|index| *index == marker_index)?;
        self.type_annotation_from_tokens(&tokens, marker + 1)
            .map(|(annotation, _)| annotation)
    }

    fn result_annotation_after(
        &self,
        node: &CstNode,
        marker_index: usize,
    ) -> Option<ResultAnnotation> {
        let tokens = self.node_token_indices(node);
        let marker = tokens.iter().position(|index| *index == marker_index)?;
        self.result_annotation_from_tokens(&tokens, marker + 1)
            .map(|(annotation, _)| annotation)
    }

    fn result_annotation_from_tokens(
        &self,
        tokens: &[usize],
        start: usize,
    ) -> Option<(ResultAnnotation, usize)> {
        if tokens
            .get(start)
            .is_some_and(|token| self.tree.tokens[*token].kind == TokenKind::LParen)
        {
            let mut values = Vec::new();
            let mut index = start + 1;
            while index < tokens.len() {
                match self.tree.tokens[tokens[index]].kind {
                    TokenKind::RParen => break,
                    TokenKind::Comma => {
                        index += 1;
                    }
                    // `#rest` results are refused by `report_rest_results`;
                    // the value after it is left out, so nothing else
                    // reports on it.
                    TokenKind::Symbol
                        if self.tree.tokens[tokens[index]].text(&self.tree.source) == "#rest" =>
                    {
                        index = self
                            .named_result(tokens, index + 1)
                            .or_else(|| self.type_annotation_from_tokens(tokens, index + 1))
                            .map_or(index + 1, |(_, next)| next);
                    }
                    _ => {
                        if let Some((annotation, next)) = self.named_result(tokens, index) {
                            values.push(annotation);
                            index = next;
                        } else if let Some((annotation, next)) =
                            self.type_annotation_from_tokens(tokens, index)
                        {
                            values.push(annotation);
                            index = next;
                        } else {
                            index += 1;
                        }
                    }
                }
            }
            let end = tokens
                .get(index)
                .copied()
                .unwrap_or_else(|| *tokens.get(start).unwrap_or(&tokens[start]));
            return Some((
                ResultAnnotation {
                    values,
                    span: self.tree.tokens[tokens[start]]
                        .span
                        .cover(self.tree.tokens[end].span),
                },
                index.saturating_add(1),
            ));
        }
        self.type_annotation_from_tokens(tokens, start)
            .map(|(annotation, next)| {
                (
                    ResultAnnotation {
                        span: annotation.span(),
                        values: vec![annotation],
                    },
                    next,
                )
            })
    }

    /// Parses a named result at `index`, Dylan's `name :: <type>` or a bare
    /// `name`, which is an `<object>`. The name only documents the result,
    /// so the annotation is its type. `None` when `index` starts a type
    /// instead, such as `limited(...)`.
    fn named_result(&self, tokens: &[usize], index: usize) -> Option<(TypeExpr, usize)> {
        let token = |index: usize| tokens.get(index).map(|token| self.tree.tokens[*token]);
        let name = token(index).filter(|token| token.kind == TokenKind::Ident)?;
        match token(index + 1)?.kind {
            TokenKind::DoubleColon => self.type_annotation_from_tokens(tokens, index + 2),
            TokenKind::Comma | TokenKind::RParen => Some((
                TypeExpr::Named {
                    name: "<object>".into(),
                    span: name.span,
                },
                index + 1,
            )),
            _ => None,
        }
    }

    /// Reports each `#rest` result in the result annotation following the
    /// arrow token `arrow` of `node`. Dylan allows any number of further
    /// values there, but a Loko call returns a count its callee fixes.
    fn report_rest_results(&mut self, node: &CstNode, arrow: usize) {
        let tokens = self.node_token_indices(node);
        let Some(start) = tokens.iter().position(|index| *index == arrow) else {
            return;
        };
        for index in &tokens[start..] {
            let token = self.tree.tokens[*index];
            if token.kind == TokenKind::Symbol && token.text(&self.tree.source) == "#rest" {
                self.diagnostics.push(Diagnostic::error(
                    token.span,
                    DiagnosticCode::AstRestResultsUnsupported,
                ));
            }
        }
    }

    fn type_annotation_from_tokens(
        &self,
        tokens: &[usize],
        mut index: usize,
    ) -> Option<(TypeExpr, usize)> {
        let start = index;
        let kind_at = |index: usize| tokens.get(index).map(|token| self.tree.tokens[*token].kind);
        let ident_at = |index: usize, text: &str| {
            tokens.get(index).is_some_and(|token| {
                let token = self.tree.tokens[*token];
                token.kind == TokenKind::Ident && token.text(&self.tree.source) == text
            })
        };
        if ident_at(index, "callable") {
            let callable_token = self.tree.tokens[tokens[index]];
            if kind_at(index + 1)? != TokenKind::LParen {
                return None;
            }
            index += 2;
            let mut params = Vec::new();
            let mut keywords = Vec::new();
            let mut in_keywords = false;
            while index < tokens.len() {
                let token = self.tree.tokens[tokens[index]];
                match token.kind {
                    TokenKind::RParen => break,
                    TokenKind::Comma => {
                        index += 1;
                    }
                    TokenKind::Symbol if token.text(&self.tree.source) == "#key" => {
                        in_keywords = true;
                        index += 1;
                    }
                    TokenKind::Ident if in_keywords => {
                        let name = token.text(&self.tree.source).to_string();
                        if kind_at(index + 1)? != TokenKind::DoubleColon {
                            return None;
                        }
                        let (annotation, next) =
                            self.type_annotation_from_tokens(tokens, index + 2)?;
                        keywords.push((name, annotation));
                        index = next;
                    }
                    _ => {
                        let (annotation, next) = self.type_annotation_from_tokens(tokens, index)?;
                        params.push(annotation);
                        index = next;
                    }
                }
            }
            if kind_at(index)? != TokenKind::RParen || kind_at(index + 1)? != TokenKind::Arrow {
                return None;
            }
            let (results, next) = self.result_annotation_from_tokens(tokens, index + 2)?;
            let span = callable_token.span.cover(results.span);
            return Some((
                TypeExpr::Callable {
                    signature: CallableTypeExpr {
                        params,
                        keywords,
                        results,
                    },
                    span,
                },
                next,
            ));
        }
        if ident_at(index, "limited") && kind_at(index + 1) == Some(TokenKind::LParen) {
            return self.limited_type_from_tokens(tokens, index);
        }
        if (ident_at(index, "type-union") || ident_at(index, "false-or"))
            && kind_at(index + 1) == Some(TokenKind::LParen)
        {
            let constructor = self.tree.tokens[tokens[index]];
            index += 2;
            let mut members = Vec::new();
            loop {
                let (member, next) = self.type_annotation_from_tokens(tokens, index)?;
                members.push(member);
                index = next;
                match kind_at(index)? {
                    TokenKind::Comma if kind_at(index + 1) == Some(TokenKind::RParen) => {
                        index += 1;
                        break;
                    }
                    TokenKind::Comma => index += 1,
                    TokenKind::RParen => break,
                    _ => return None,
                }
            }
            let span = constructor.span.cover(self.tree.tokens[tokens[index]].span);
            let ty = if constructor.text(&self.tree.source) == "false-or" {
                let [base] = <[TypeExpr; 1]>::try_from(members).ok()?;
                TypeExpr::FalseOr {
                    base: Box::new(base),
                    span,
                }
            } else {
                TypeExpr::Union { members, span }
            };
            return Some((ty, index + 1));
        }
        if ident_at(index, "singleton") && kind_at(index + 1) == Some(TokenKind::LParen) {
            let constructor = self.tree.tokens[tokens[index]];
            index += 2;
            let negative = kind_at(index) == Some(TokenKind::Minus);
            if negative {
                index += 1;
            }
            let token = self.tree.tokens[*tokens.get(index)?];
            let text = token.text(&self.tree.source);
            let value = match (token.kind, text) {
                (TokenKind::Bool, "#t") if !negative => SingletonLiteral::Boolean(true),
                (TokenKind::Bool, "#f") if !negative => SingletonLiteral::Boolean(false),
                (TokenKind::Number, digits) => integer_bound(negative, digits).map_or_else(
                    || {
                        SingletonLiteral::Unsupported(if negative {
                            format!("-{digits}")
                        } else {
                            digits.into()
                        })
                    },
                    SingletonLiteral::Integer,
                ),
                _ => return None,
            };
            if kind_at(index + 1)? != TokenKind::RParen {
                return None;
            }
            let span = constructor
                .span
                .cover(self.tree.tokens[tokens[index + 1]].span);
            return Some((TypeExpr::Singleton { value, span }, index + 2));
        }
        let class_object = kind_at(index) == Some(TokenKind::Class);
        if class_object {
            index += 1;
        }
        let type_token = self.tree.tokens[tokens.get(index).copied()?];
        if type_token.kind != TokenKind::TypeName {
            return None;
        }
        let name = type_token.text(&self.tree.source).to_string();
        let annotation = if class_object {
            TypeExpr::ClassObject {
                name,
                span: self.tree.tokens[tokens[start]].span.cover(type_token.span),
            }
        } else {
            TypeExpr::Named {
                name,
                span: type_token.span,
            }
        };
        Some((annotation, index + 1))
    }

    /// Parses `limited(<base>, keyword: bound, ...)` starting at the
    /// `limited` token `index`; the grammar has already checked its shape.
    fn limited_type_from_tokens(
        &self,
        tokens: &[usize],
        index: usize,
    ) -> Option<(TypeExpr, usize)> {
        let token = |index: usize| tokens.get(index).map(|token| self.tree.tokens[*token]);
        let limited_token = token(index)?;
        let (base, mut index) = self.type_annotation_from_tokens(tokens, index + 2)?;
        let mut options = Vec::new();
        while token(index)?.kind == TokenKind::Comma {
            let keyword = token(index + 1)?;
            if keyword.kind != TokenKind::Ident || token(index + 2)?.kind != TokenKind::Colon {
                return None;
            }
            index += 3;
            let first = token(index)?;
            let negative = first.kind == TokenKind::Minus;
            if negative {
                index += 1;
            }
            let number = token(index)?;
            if number.kind != TokenKind::Number {
                return None;
            }
            index += 1;
            let span = first.span.cover(number.span);
            options.push(TypeOption {
                keyword: keyword.text(&self.tree.source).to_string(),
                text: self.tree.source[span.start..span.end].to_string(),
                value: integer_bound(negative, number.text(&self.tree.source)),
                span: keyword.span.cover(number.span),
            });
        }
        let close = token(index)?;
        if close.kind != TokenKind::RParen {
            return None;
        }
        Some((
            TypeExpr::Limited(LimitedTypeExpr {
                base: Box::new(base),
                options,
                span: limited_token.span.cover(close.span),
            }),
            index + 1,
        ))
    }

    /// The name a restart or exception clause binds its condition to, as
    /// in `restart e :: <c>` or `exception (e :: <c>)`.
    fn first_restart_condition_name(&self, node: &CstNode) -> Option<(Span, &'tree str)> {
        let name = node.child_nodes(CstKind::RestartName).next()?;
        Some((name.span, &self.tree.source[name.span.start..name.span.end]))
    }

    fn definition_name_after(&self, node: &CstNode, keyword: TokenKind) -> String {
        let mut saw_keyword = false;
        for child in &node.children {
            let CstElement::Token(index) = child else {
                continue;
            };
            let token = self.tree.tokens[*index];
            if token.kind == keyword {
                saw_keyword = true;
            } else if saw_keyword && token.kind == TokenKind::Ident {
                return token.text(&self.tree.source).to_string();
            }
        }
        String::new()
    }
}

fn let_pattern_name(pattern: &LetPattern) -> String {
    match pattern {
        LetPattern::Name(binding) => binding.name.clone(),
        LetPattern::Tuple { bindings, .. } => {
            let names = bindings
                .iter()
                .map(|binding| binding.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("({names})")
        }
    }
}

fn let_pattern_definition(pattern: &LetPattern) -> DefinitionId {
    match pattern {
        LetPattern::Name(binding) => binding.definition,
        LetPattern::Tuple { bindings, .. } => bindings.first().map_or_else(
            || {
                DefinitionId::new(
                    SourceFileId::ANONYMOUS,
                    DefinitionKind::Local,
                    "",
                    "tuple-let",
                )
            },
            |binding| binding.definition,
        ),
    }
}

/// The kernel-only name `collection[key]` calls, the kernel's `element`
/// generic: a `%` cannot appear in a source name, so a program's own
/// `element` does not take element syntax from it, as Dylan's `[]` always
/// means the `dylan` module's `element`.
pub const KERNEL_ELEMENT: &str = "%element";

/// The kernel-only name of `list`, which a list literal `#(a, b)` calls: a
/// `%` cannot appear in a source name, so no program can shadow it.
pub const KERNEL_LIST: &str = "%list";

/// The kernel-only name `collection[key] := value` calls, the kernel's
/// `element-setter` generic; see [`KERNEL_ELEMENT`].
pub const KERNEL_ELEMENT_SETTER: &str = "%element-setter";

/// The callee `as(<string-position>, s, n)` calls. It is not a name, so
/// source cannot call it any other way.
pub const POSITION_FROM_OFFSET: &str = "as(<string-position>, ...)";

/// The argument nodes of a call that are not keyword arguments, in order.
fn regular_arg_nodes(node: &CstNode) -> Vec<&CstNode> {
    node.child_nodes(CstKind::ArgList)
        .flat_map(|list| &list.children)
        .filter_map(|child| match child {
            CstElement::Node(expr) if expr.kind != CstKind::KeywordArg => Some(expr),
            _ => None,
        })
        .collect()
}

/// The `<integer>` a type option's bound writes: `digits`, negated when
/// `negative`, or `None` when that is not a plain integer literal in range.
fn integer_bound(negative: bool, digits: &str) -> Option<i64> {
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let magnitude = digits.parse::<i128>().ok()?;
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

fn let_pattern_scalar_annotation(pattern: &LetPattern) -> Option<TypeExpr> {
    match pattern {
        LetPattern::Name(binding) => binding.type_annotation.clone(),
        LetPattern::Tuple { .. } => None,
    }
}

const GENERATED_FUNCTION_TAG: u64 = 0x1000;
const GENERATED_BLOCK_TAG: u64 = 0x1001;
const GENERATED_CLASS_TAG: u64 = 0x1002;
const GENERATED_SLOT_TAG: u64 = 0x1003;
const GENERATED_EXPR_TAG: u64 = 0x1100;

struct FrontendFormLowering {
    source_file: SourceFileId,
    diagnostics: Vec<Diagnostic>,
}

impl FrontendFormLowering {
    fn lower_form(
        &mut self,
        form: &FrontendForm,
        region_slug: &str,
        form_index: usize,
        module: &mut Module,
    ) {
        match &form.kind {
            FrontendFormKind::Function(function) => module.functions.push(Function {
                id: self.generated_id(
                    GENERATED_FUNCTION_TAG,
                    &format!("{region_slug}:f{form_index}:{}", function.name),
                    form.source_span,
                ),
                definition: self.definition(DefinitionKind::Function, &function.name, ""),
                name: function.name.clone(),
                params: Vec::new(),
                keywords: Vec::new(),
                rest: None,
                return_type: None,
                body: self.lower_function_body(form, region_slug, form_index),
                strict: false,
                span: form.source_span,
            }),
            FrontendFormKind::Class(class) => module.classes.push(Class {
                id: self.generated_id(
                    GENERATED_CLASS_TAG,
                    &format!("{region_slug}:f{form_index}:{}", class.name),
                    form.source_span,
                ),
                definition: self.definition(DefinitionKind::Class, &class.name, ""),
                name: class.name.clone(),
                superclass: Some(class.superclass.clone()),
                superclass_span: form.source_span,
                sealing: Sealing::Open,
                is_abstract: false,
                slots: class
                    .slots
                    .iter()
                    .enumerate()
                    .map(|(slot_index, slot)| {
                        self.lower_slot_form(slot, &class.name, region_slug, form_index, slot_index)
                    })
                    .collect(),
                span: form.source_span,
            }),
        }
    }

    fn lower_function_body(
        &mut self,
        form: &FrontendForm,
        region_slug: &str,
        form_index: usize,
    ) -> Block {
        let FrontendFormKind::Function(function) = &form.kind else {
            return Block {
                id: self.generated_id(
                    GENERATED_BLOCK_TAG,
                    &format!("{region_slug}:f{form_index}:invalid-body"),
                    form.source_span,
                ),
                statements: Vec::new(),
                result: Expr::Error {
                    id: self.generated_id(
                        GENERATED_EXPR_TAG,
                        &format!("{region_slug}:f{form_index}:invalid-expression"),
                        form.source_span,
                    ),
                    span: form.source_span,
                },
                span: form.source_span,
            };
        };
        let result = self.lower_frontend_expression(&function.body);
        Block {
            id: self.generated_id(
                GENERATED_BLOCK_TAG,
                &format!("{region_slug}:f{form_index}:body"),
                form.source_span,
            ),
            statements: Vec::new(),
            result,
            span: form.source_span,
        }
    }

    fn lower_slot_form(
        &self,
        slot: &crate::grammar_frontend::FrontendSlot,
        class_name: &str,
        region_slug: &str,
        form_index: usize,
        slot_index: usize,
    ) -> Slot {
        Slot {
            id: self.generated_id(
                GENERATED_SLOT_TAG,
                &format!("{region_slug}:f{form_index}:s{slot_index}:{}", slot.name),
                slot.source_span,
            ),
            definition: self.definition(DefinitionKind::Slot, &slot.name, class_name),
            name: slot.name.clone(),
            type_annotation: Some(TypeExpr::Named {
                name: slot.type_name.clone(),
                span: slot.source_span,
            }),
            type_span: slot.source_span,
            init_keyword: slot.init_keyword.clone(),
            init_keyword_span: slot.source_span,
            required_init_keyword: slot.required_init_keyword,
            init: None,
            allocation: SlotAllocation::Instance,
            mutability: if slot.constant {
                SlotMutability::Constant
            } else {
                SlotMutability::Mutable
            },
            span: slot.source_span,
        }
    }

    fn lower_frontend_expression(&mut self, expression: &FrontendExpression) -> Expr {
        match expression {
            FrontendExpression::Integer { value, source_span } => Expr::Number {
                id: self.expr_id("frontend-integer", *source_span),
                value: *value,
                span: *source_span,
            },
            FrontendExpression::Float { value, source_span } => Expr::Float {
                id: self.expr_id("frontend-float", *source_span),
                value: *value,
                span: *source_span,
            },
            FrontendExpression::Negate { value, source_span } => Expr::UnaryMinus {
                id: self.expr_id("frontend-negate", *source_span),
                expr: Box::new(self.lower_frontend_expression(value)),
                span: *source_span,
            },
            FrontendExpression::Name { name, source_span } => Expr::Name {
                id: self.expr_id("frontend-name", *source_span),
                name: name.clone(),
                span: *source_span,
            },
            FrontendExpression::Call {
                callee,
                args,
                source_span,
            } => Expr::Call {
                id: self.expr_id("frontend-call", *source_span),
                callee: callee.clone(),
                args: args
                    .iter()
                    .map(|arg| self.lower_frontend_expression(arg))
                    .collect(),
                keywords: Vec::new(),
                span: *source_span,
            },
            FrontendExpression::Binary {
                op,
                lhs,
                rhs,
                source_span,
            } => Expr::Binary {
                id: self.expr_id("frontend-binary", *source_span),
                op: match op {
                    FrontendBinaryOp::Add => BinaryOp::Add,
                    FrontendBinaryOp::Sub => BinaryOp::Sub,
                    FrontendBinaryOp::Mul => BinaryOp::Mul,
                    FrontendBinaryOp::Div => BinaryOp::Div,
                },
                lhs: Box::new(self.lower_frontend_expression(lhs)),
                rhs: Box::new(self.lower_frontend_expression(rhs)),
                span: *source_span,
            },
        }
    }

    fn generated_id(&self, tag: u64, name: &str, span: Span) -> AstNodeId {
        AstNodeId::generated(self.source_file, tag, name, span.start, span.end)
    }

    fn expr_id(&self, name: &str, span: Span) -> AstNodeId {
        self.generated_id(GENERATED_EXPR_TAG, name, span)
    }

    fn definition(&self, kind: DefinitionKind, name: &str, discriminator: &str) -> DefinitionId {
        DefinitionId::new(self.source_file, kind, name, discriminator)
    }
}

/// Returns whether a lexed `Number` token spells a float rather than an
/// integer: floats are exactly the numbers with a fraction or an exponent.
/// Splits a numeric literal into its digits and its 32-bit type suffix, if
/// it has one.
fn split_number_suffix(text: &str) -> Option<(&str, &'static str)> {
    crate::syntax::NUMBER_SUFFIXES
        .iter()
        .find_map(|suffix| text.strip_suffix(suffix).map(|digits| (digits, *suffix)))
}

fn is_float_literal_text(text: &str) -> bool {
    text.bytes().any(|byte| matches!(byte, b'.' | b'e' | b'E'))
}

/// Decodes a string literal's text, quotes included, such as `"a\tb"`, or
/// returns `None` when it is malformed.
#[must_use]
pub fn decode_string_literal(text: &str) -> Option<String> {
    let body = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut decoded = String::new();
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        decoded.push(if ch == '\\' {
            decode_escape(&mut chars)?
        } else {
            ch
        });
    }
    Some(decoded)
}

/// Decodes a character literal's text, `'a'` or `'\n'`: exactly one
/// character or escape between single quotes. Returns `None` when it is
/// malformed.
#[must_use]
pub fn decode_character_literal(text: &str) -> Option<char> {
    let body = text.strip_prefix('\'')?.strip_suffix('\'')?;
    let mut chars = body.chars();
    let value = match chars.next()? {
        '\\' => decode_escape(&mut chars)?,
        '\'' => return None,
        ch => ch,
    };
    chars.next().is_none().then_some(value)
}

/// Decodes the escape after a backslash, the same in string and character
/// literals: `\n`, `\t`, `\r`, `\0`, `\\`, `\"`, `\'`, and `\u{...}` with
/// one to six hex digits naming a Unicode scalar value.
fn decode_escape(chars: &mut core::str::Chars<'_>) -> Option<char> {
    Some(match chars.next()? {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        '"' => '"',
        '\'' => '\'',
        '\\' => '\\',
        'u' => {
            if chars.next()? != '{' {
                return None;
            }
            let rest = chars.as_str();
            let close = rest.find('}')?;
            let digits = &rest[..close];
            if digits.is_empty() || digits.len() > 6 {
                return None;
            }
            let value = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
            *chars = rest[close + 1..].chars();
            value
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grammar_frontend;
    use crate::identity::SourceFileId;
    use crate::syntax;

    fn parse(source: &str) -> syntax::SyntaxTree {
        grammar_frontend::parse_file(SourceFileId::ANONYMOUS, source).syntax
    }

    fn parse_file(source_file: SourceFileId, source: &str) -> syntax::SyntaxTree {
        grammar_frontend::parse_file(source_file, source).syntax
    }

    #[test]
    fn string_pieces_keep_escaped_quotes_and_join_after_a_backslash() {
        let tree = parse(r#"define function f() "a\"b\\" "λ" end;"#);
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let Expr::String { value, span, .. } = &module.functions[0].body.result else {
            panic!("expected a joined string");
        };
        assert_eq!(value, "a\"b\\λ");
        assert_eq!(&tree.source[span.start..span.end], r#""a\"b\\" "λ""#);
    }

    #[test]
    fn symbol_literals_round_trip_as_one_token() {
        for expected in ["a \" b", "t!", "f!", "end", "λ\\"] {
            let literal = interloko_runtime::symbol_literal(expected);
            let tree = parse(&format!("define function f() {literal} end;"));
            assert_eq!(tree.diagnostics, Vec::new(), "{literal}");
            let module = lower(&tree);
            assert_eq!(module.diagnostics, Vec::new(), "{literal}");
            let Expr::Symbol { name, span, .. } = &module.functions[0].body.result else {
                panic!("expected a symbol for {literal}");
            };
            assert_eq!(name, expected);
            assert_eq!(&tree.source[span.start..span.end], literal);
            assert!(
                tree.tokens
                    .iter()
                    .any(|token| token.kind == TokenKind::Symbol && token.span == *span)
            );
        }
    }

    #[test]
    fn a_quoted_symbol_requires_one_string_immediately_after_the_hash() {
        for literal in [r##"# "a""##, r##"#"a" "b""##, r##"#"a\""##] {
            let tree = parse(&format!("define function f() {literal} end;"));
            assert!(!tree.diagnostics.is_empty(), "{literal}");
        }
    }

    #[test]
    fn nested_blocks_bind_their_own_exit_names() {
        let tree = parse(
            "define function main() => <integer>\n  \
             block (outer)\n    block (inner) inner(1) end\n  end\nend;",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let Expr::Block {
            exit: Some(outer),
            body,
            ..
        } = &module.functions[0].body.result
        else {
            panic!("expected the outer block");
        };
        assert_eq!(outer.name, "outer");
        let Expr::Block {
            exit: Some(inner), ..
        } = &body.result
        else {
            panic!("expected the inner block");
        };
        assert_eq!(inner.name, "inner");
    }

    #[test]
    fn bodies_hold_statements_loops_and_local_assignments() {
        let tree = parse(
            "define function main() => <integer>\n  \
             let n = 0;\n  \
             n:=1;\n  \
             while (n < 10) n := n * 2 end;\n  \
             until (n = 0) let m = n; n := m - 1; end;\n  \
             n;\nend;",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let body = &module.functions[0].body;
        let [
            Statement::Let(_),
            Statement::Expr(Expr::Assign { name, .. }),
            Statement::Expr(Expr::Loop {
                kind: LoopKind::While,
                ..
            }),
            Statement::Expr(Expr::Loop {
                kind: LoopKind::Until,
                body: until_body,
                ..
            }),
        ] = body.statements.as_slice()
        else {
            panic!("unexpected statements {:?}", body.statements);
        };
        assert_eq!(name, "n");
        // A trailing `;` separates, so the last expression is the result.
        assert!(matches!(&body.result, Expr::Name { name, .. } if name == "n"));
        assert_eq!(until_body.statements.len(), 1);
        assert!(matches!(&until_body.result, Expr::Assign { .. }));
        assert!(body.assigns("n"));
        assert!(!body.assigns("m"));
    }

    #[test]
    fn numeric_for_clauses_keep_each_expression_with_its_word() {
        let tree = parse(
            "define function main() => <integer>\n  \
             let n = 0;\n  \
             for (i :: <integer> from 1 to n + 2 by -1) n := n + i end;\n  \
             for (from from to above by) n := from end;\n  \
             for (k from 0) n := k end;\n  \
             n\nend;",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let statements = &module.functions[0].body.statements;
        let [
            Statement::Let(_),
            Statement::Expr(Expr::For { clauses: first, .. }),
            Statement::Expr(Expr::For {
                clauses: second, ..
            }),
            Statement::Expr(Expr::For { clauses: third, .. }),
        ] = statements.as_slice()
        else {
            panic!("unexpected statements {statements:?}");
        };
        let numeric = |clauses: &[ForClause]| match clauses {
            [ForClause::Numeric(clause)] => clause.clone(),
            other => panic!("expected one numeric clause, got {other:?}"),
        };
        let (first, second, third) = (numeric(first), numeric(second), numeric(third));
        assert_eq!(first.binding.name, "i");
        assert!(first.binding.type_annotation.is_some());
        assert!(matches!(*first.start, Expr::Number { value: 1, .. }));
        assert!(matches!(
            first
                .bound
                .as_ref()
                .map(|(bound, value)| (*bound, &**value)),
            Some((ForBound::To, Expr::Binary { .. }))
        ));
        assert!(matches!(
            first.step.as_deref(),
            Some(Expr::Number { value: -1, .. } | Expr::UnaryMinus { .. })
        ));
        // The words are not reserved: they name locals too, and an
        // expression after a word belongs to that word.
        assert_eq!(second.binding.name, "from");
        assert!(matches!(&*second.start, Expr::Name { name, .. } if name == "to"));
        assert!(matches!(
            second.bound.as_ref().map(|(bound, value)| (*bound, &**value)),
            Some((ForBound::Above, Expr::Name { name, .. })) if name == "by"
        ));
        assert!(second.step.is_none());
        assert_eq!(third.binding.name, "k");
        assert!(third.bound.is_none() && third.step.is_none());
    }

    #[test]
    fn for_clauses_mix_collections_and_counters_in_order() {
        let tree = parse(
            "define function main() => <integer>\n  \
             for (x :: <integer> in v, i from 0, in in in) 0 end;\n  \
             0\nend;",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        let [Statement::Expr(Expr::For { clauses, .. })] =
            module.functions[0].body.statements.as_slice()
        else {
            panic!("unexpected statements");
        };
        let [
            ForClause::Collection(first),
            ForClause::Numeric(second),
            ForClause::Collection(third),
        ] = clauses.as_slice()
        else {
            panic!("unexpected clauses {clauses:?}");
        };
        assert_eq!(first.binding.name, "x");
        assert!(first.binding.type_annotation.is_some());
        assert!(matches!(&*first.collection, Expr::Name { name, .. } if name == "v"));
        assert_eq!(second.binding.name, "i");
        // `in` is not reserved either.
        assert_eq!(third.binding.name, "in");
        assert!(matches!(&*third.collection, Expr::Name { name, .. } if name == "in"));
    }

    #[test]
    fn a_local_method_group_binds_each_method_to_its_name() {
        let tree = parse(
            "define function f()\n  \
               local method even? (n) odd?(n) end, method odd? (n :: <integer>) => <boolean> #t end;\n  \
               local method one () 1 end;\n  even?(1)\nend;",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let groups = module.functions[0]
            .body
            .statements
            .iter()
            .map(|statement| match statement {
                Statement::Local(methods) => methods
                    .iter()
                    .map(|method| {
                        assert!(matches!(method.function, Expr::Function { .. }));
                        method.name.as_str()
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        assert_eq!(groups, [vec!["even?", "odd?"], vec!["one"]]);
        let Statement::Local(methods) = &module.functions[0].body.statements[0] else {
            panic!("expected a local method group");
        };
        assert!(local_methods_recursive(methods));
        let Statement::Local(methods) = &module.functions[0].body.statements[1] else {
            panic!("expected a local method group");
        };
        assert!(!local_methods_recursive(methods));
    }

    #[test]
    fn an_escaped_operator_is_the_name_of_its_function() {
        let tree = parse("define function f() #[\\+, \\==, \\~=, \\<=, \\-] end;");
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let Expr::Vector { elements, .. } = &module.functions[0].body.result else {
            panic!("expected a vector literal");
        };
        let names = elements
            .iter()
            .map(|element| match element {
                Expr::Name { name, .. } => name.as_str(),
                _ => "?",
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["+", "==", "~=", "<=", "-"]);
        // `\&` names no function: `&` is a form, not an operator call.
        assert!(!parse("define function f() \\& end;").diagnostics.is_empty());
    }

    #[test]
    fn definition_adjectives_set_sealing_and_abstractness() {
        let tree = parse(
            "define sealed abstract class <shape> (<object>)\nend;\n\
             define open concrete class <circle> (<shape>)\nend;\n\
             define class <square> (<shape>)\nend;\n\
             define sealed generic area(s :: <shape>) => <integer>;\n\
             define open generic name(s :: <shape>);\n\
             define generic size(s :: <shape>);",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let classes = module
            .classes
            .iter()
            .map(|class| (class.name.as_str(), class.sealing, class.is_abstract))
            .collect::<Vec<_>>();
        assert_eq!(
            classes,
            [
                ("<shape>", Sealing::Sealed, true),
                ("<circle>", Sealing::Open, false),
                ("<square>", Sealing::Open, false),
            ]
        );
        let generics = module
            .generics
            .iter()
            .map(|generic| (generic.name.as_str(), generic.sealing))
            .collect::<Vec<_>>();
        assert_eq!(
            generics,
            [
                ("area", Sealing::Sealed),
                ("name", Sealing::Open),
                ("size", Sealing::Open)
            ]
        );
    }

    #[test]
    fn repeated_or_contradictory_adjectives_are_reported() {
        let tree = parse(
            "define sealed open class <a> (<object>)\nend;\n\
             define abstract abstract class <b> (<object>)\nend;\n\
             define concrete abstract class <c> (<object>)\nend;\n\
             define open sealed generic g(x);",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        let reported = module
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            reported,
            [
                DiagnosticCode::AstConflictingAdjectives,
                DiagnosticCode::AstDuplicateAdjective,
                DiagnosticCode::AstConflictingAdjectives,
                DiagnosticCode::AstConflictingAdjectives,
            ]
        );
        // The first adjective of a contradictory pair is the one kept.
        assert_eq!(module.classes[0].sealing, Sealing::Sealed);
        assert!(!module.classes[2].is_abstract);
        assert_eq!(module.generics[0].sealing, Sealing::Open);
    }

    #[test]
    fn adjectives_belong_only_to_the_definitions_that_take_them() {
        let tree = parse("define abstract generic g(x);");
        assert!(!tree.diagnostics.is_empty(), "a generic cannot be abstract");
        let tree = parse("define sealed function f() => <integer>\n  1\nend;");
        assert!(!tree.diagnostics.is_empty(), "a function cannot be sealed");
        let tree = parse("define strict class <c> (<object>)\nend;");
        assert!(!tree.diagnostics.is_empty(), "a class cannot be strict");
    }

    #[test]
    fn strict_marks_functions_methods_generics_and_constants() {
        let tree = parse(
            "define strict sealed generic area(s :: <object>) => <integer>;\n\
             define generic name(s :: <object>);\n\
             define strict method name(s :: <object>) => <integer>\n  1\nend;\n\
             define method area(s :: <object>) => <integer>\n  2\nend;\n\
             define strict function f() => <integer>\n  3\nend;\n\
             define function g() => <integer>\n  4\nend;\n\
             define strict constant $k = 5;\n\
             define constant $j = 6;",
        );
        assert_eq!(tree.diagnostics, Vec::new());
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        assert_eq!(
            module
                .generics
                .iter()
                .map(|generic| (generic.name.as_str(), generic.strict))
                .collect::<Vec<_>>(),
            [("area", true), ("name", false)]
        );
        assert_eq!(module.generics[0].sealing, Sealing::Sealed);
        assert_eq!(
            module
                .methods
                .iter()
                .map(|method| (method.name.as_str(), method.strict))
                .collect::<Vec<_>>(),
            [("name", true), ("area", false)]
        );
        assert_eq!(
            module
                .functions
                .iter()
                .map(|function| (function.name.as_str(), function.strict))
                .collect::<Vec<_>>(),
            [("f", true), ("g", false)]
        );
        assert_eq!(
            module
                .constants
                .iter()
                .map(|constant| (constant.name.as_str(), constant.strict))
                .collect::<Vec<_>>(),
            [("$k", true), ("$j", false)]
        );

        let module = lower(&parse(
            "define strict strict function f() => <integer>\n  1\nend;",
        ));
        assert_eq!(
            module
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            [DiagnosticCode::AstDuplicateAdjective]
        );
        assert!(module.functions[0].strict);
    }

    #[test]
    fn limited_types_print_as_written_wherever_a_type_goes() {
        let written = [
            "limited(<integer>, min: -1, max: 255)",
            "limited(<integer>, max: 9)",
            "limited(<integer>, min: 0)",
            "limited(<integer>, max: 3, min: 1)",
            "callable(limited(<integer>, min: 0)) => limited(<integer>, max: 9)",
            "limited(<integer>, min: 2)",
            "limited(<integer>, min: 7)",
        ];
        let source = format!(
            "define class <c> (<object>)\n  slot s :: {6};\nend;\n\
             define function f(n :: {0}) => {1}\n  \
             let m :: {2} = n;\n  let g :: {4} = f;\n  \
             if (instance?(n, {5})) as({3}, m) else 0 end\nend;",
            written[0], written[1], written[2], written[3], written[4], written[5], written[6]
        );
        let tree = parse(&source);
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let function = &module.functions[0];
        let shown = |annotation: Option<&TypeExpr>| annotation.map(ToString::to_string);
        assert_eq!(
            shown(function.params[0].type_annotation.as_ref()).as_deref(),
            Some(written[0])
        );
        assert_eq!(
            function
                .return_type
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some(written[1])
        );
        let LetPattern::Name(m) = &function.body.lets().next().expect("a let").pattern else {
            panic!("a name binding");
        };
        assert_eq!(
            shown(m.type_annotation.as_ref()).as_deref(),
            Some(written[2])
        );
        let LetPattern::Name(g) = &function.body.lets().nth(1).expect("a let").pattern else {
            panic!("a name binding");
        };
        assert_eq!(
            shown(g.type_annotation.as_ref()).as_deref(),
            Some(written[4])
        );
        let Expr::If { arms, .. } = &function.body.result else {
            panic!("an if");
        };
        // `instance?` and `as` are calls of their names, whose type
        // arguments are type literals.
        let type_arg = |expr: &Expr, callee: &str, index: usize| match expr {
            Expr::Call {
                callee: name, args, ..
            } if name == callee => match &args[index] {
                Expr::TypeLiteral { target, .. } => target.clone(),
                other => panic!("a type literal, not {other:?}"),
            },
            other => panic!("a call of {callee}, not {other:?}"),
        };
        assert_eq!(
            type_arg(&arms[0].test, "instance?", 1).to_string(),
            written[5]
        );
        let target = type_arg(&arms[0].body.result, "as", 0);
        assert_eq!(target.to_string(), written[3]);
        let TypeExpr::Limited(limited) = target else {
            panic!("a limited type");
        };
        assert_eq!(
            (limited.bound("min"), limited.bound("max")),
            (Some(1), Some(3))
        );
        assert_eq!(
            shown(module.classes[0].slots[0].type_annotation.as_ref()).as_deref(),
            Some(written[6])
        );
    }

    #[test]
    fn lowers_function_params_lets_and_binary_result() {
        let tree =
            parse("define function add-one(x)\n  let one :: <integer> = 1;\n  x + one\nend;");
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        assert_eq!(module.functions.len(), 1);
        assert_eq!(module.functions[0].name, "add-one");
        assert_eq!(module.functions[0].params[0].name, "x");
        assert_eq!(module.functions[0].params[0].type_annotation, None);
        assert_eq!(
            module.functions[0].body.lets().next().expect("a let").name,
            "one"
        );
        assert_eq!(
            module.functions[0]
                .body
                .lets()
                .next()
                .expect("a let")
                .type_annotation
                .as_ref()
                .and_then(TypeExpr::name),
            Some("<integer>")
        );
        assert!(matches!(
            module.functions[0].body.result,
            Expr::Binary {
                op: BinaryOp::Add,
                ..
            }
        ));
    }

    #[test]
    fn lowers_function_param_and_return_annotations() {
        let tree = parse(
            "define function build(klass :: class <circle>, radius :: <integer>) => <circle>\n  make(klass, radius: radius)\nend;",
        );
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let function = &module.functions[0];
        assert_eq!(function.params[0].name, "klass");
        assert_eq!(
            function.params[0]
                .type_annotation
                .as_ref()
                .map(ToString::to_string),
            Some("class <circle>".into())
        );
        assert_eq!(function.params[1].name, "radius");
        assert_eq!(
            function.params[1]
                .type_annotation
                .as_ref()
                .map(ToString::to_string),
            Some("<integer>".into())
        );
        assert_eq!(
            function
                .return_type
                .as_ref()
                .and_then(|annotation| annotation.values.first())
                .map(ToString::to_string),
            Some("<circle>".into())
        );
    }

    #[test]
    fn keeps_callable_and_class_object_types_in_every_annotation() {
        let tree = parse(
            "define class <shape> (<object>)\n  \
             slot on-click :: callable(<integer>) => <integer>;\n  \
             slot kind :: class <shape>, init-keyword: kind:;\nend;\n\
             define generic pick(s) => callable(<integer>) => <integer>;\n\
             define method pick(s :: <shape>) => (callable(<integer>) => <integer>)\n  1\nend;\n\
             define function both() => (callable(<integer>) => (<integer>, <shape>), <integer>)\n  \
             let f = method () => callable(<integer>) => <integer> 1 end;\n  1\nend;",
        );
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let shown = |annotation: Option<&ResultAnnotation>| annotation.map(ToString::to_string);
        let slots = &module.classes[0].slots;
        assert_eq!(
            slots[0].type_annotation.as_ref().map(ToString::to_string),
            Some("callable(<integer>) => <integer>".into())
        );
        assert_eq!(
            slots[1].type_annotation.as_ref().map(ToString::to_string),
            Some("class <shape>".into())
        );
        assert_eq!(
            shown(module.generics[0].return_type.as_ref()),
            Some("callable(<integer>) => <integer>".into())
        );
        assert_eq!(
            shown(module.methods[0].return_type.as_ref()),
            Some("callable(<integer>) => <integer>".into())
        );
        let both = &module.functions[0];
        assert_eq!(
            shown(both.return_type.as_ref()),
            Some("(callable(<integer>) => (<integer>, <shape>), <integer>)".into())
        );
        let Some(Expr::Function { return_type, .. }) =
            both.body.lets().next().map(|binding| &binding.value)
        else {
            panic!("function expression");
        };
        assert_eq!(
            shown(return_type.as_ref()),
            Some("callable(<integer>) => <integer>".into())
        );
    }

    #[test]
    fn named_results_keep_their_types_and_a_bare_name_is_an_object() {
        let tree = parse(
            "define generic g(x) => (n :: <integer>);\n\
             define function f(x) => (sum :: <integer>, value, limited(<integer>, min: 0))\n  \
             let h = method () => (r :: callable(<integer>) => (c :: <integer>)) 1 end;\n  1\nend;\n\
             define function r() => (first :: <integer>, #rest others)\n  1\nend;",
        );
        let module = lower(&tree);
        let shown = |annotation: Option<&ResultAnnotation>| annotation.map(ToString::to_string);
        assert_eq!(
            shown(module.generics[0].return_type.as_ref()),
            Some("<integer>".into())
        );
        let f = &module.functions[0];
        assert_eq!(
            shown(f.return_type.as_ref()),
            Some("(<integer>, <object>, limited(<integer>, min: 0))".into())
        );
        let Some(Expr::Function { return_type, .. }) =
            f.body.lets().next().map(|binding| &binding.value)
        else {
            panic!("function expression");
        };
        assert_eq!(
            shown(return_type.as_ref()),
            Some("callable(<integer>) => <integer>".into())
        );
        // A `#rest` result is refused, and left out of the annotation.
        assert_eq!(
            shown(module.functions[1].return_type.as_ref()),
            Some("<integer>".into())
        );
        assert_eq!(
            module
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            vec![DiagnosticCode::AstRestResultsUnsupported]
        );
    }

    #[test]
    fn reports_class_object_and_callable_types_where_a_class_is_needed() {
        let tree = parse(
            "define generic run(f);\n\
             define method run(f :: callable(<integer>) => <integer>)\n  0\nend;\n\
             define method run(c :: class <shape>)\n  0\nend;",
        );
        let module = lower(&tree);
        let codes = module
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            [
                DiagnosticCode::AstAnnotationNotClass,
                DiagnosticCode::AstAnnotationNotClass
            ]
        );
        assert!(
            module
                .methods
                .iter()
                .all(|method| method.params[0].specializer.is_none())
        );
    }

    #[test]
    fn lowers_constant_annotations() {
        let tree = parse("define constant $answer :: <integer> = 42;");
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        assert_eq!(module.constants[0].name, "$answer");
        assert_eq!(
            module.constants[0]
                .type_annotation
                .as_ref()
                .and_then(TypeExpr::name),
            Some("<integer>")
        );
    }

    #[test]
    fn lowers_call_arguments() {
        let tree = parse("define function main()\n  add(40, 2)\nend;");
        let module = lower(&tree);
        let Expr::Call { callee, args, .. } = &module.functions[0].body.result else {
            panic!("expected call");
        };
        assert_eq!(callee, "add");
        assert_eq!(args.len(), 2);
    }

    #[test]
    fn lowers_staged_frontend_expressions_without_text_reparse() {
        let source = "// grammar-activate: calculator\n\n\
                      // staged-loko: calculator\n\
                      helper = 40\n\
                      // end-staged-loko\n\n\
                      // staged-loko: calculator\n\
                      main = helper() + 2\n\
                      // end-staged-loko\n";
        let report = grammar_frontend::parse_file(SourceFileId::from_path("staged.loko"), source);
        assert_eq!(report.diagnostics, Vec::new());
        let module = lower_with_frontend_forms(&report.syntax, &report.staged_regions);
        assert_eq!(module.diagnostics, Vec::new());
        assert_eq!(module.functions.len(), 2);

        let main = module
            .functions
            .iter()
            .find(|function| function.name == "main")
            .expect("staged main function should be lowered");
        let Expr::Binary {
            op: BinaryOp::Add,
            lhs,
            rhs,
            ..
        } = &main.body.result
        else {
            panic!("expected structural binary expression");
        };
        assert!(matches!(
            lhs.as_ref(),
            Expr::Call { callee, args, .. } if callee == "helper" && args.is_empty()
        ));
        assert!(matches!(rhs.as_ref(), Expr::Number { value: 2, .. }));
    }

    #[test]
    fn lowers_instance_tests_and_casts() {
        let tree = parse(
            "define class <circle> (<object>)\n  slot radius :: <integer>;\nend;\n\
             define function main(x :: <object>) => <integer>\n  if (instance?(x, <circle>)) as(<circle>, x).radius else 0 end\nend;",
        );
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        let Expr::If { arms, .. } = &module.functions[0].body.result else {
            panic!("expected if");
        };
        // Both are calls of their names, which sem resolves.
        assert!(matches!(
            &arms[0].test,
            Expr::Call { callee, args, .. } if callee == "instance?"
                && matches!(&args[1], Expr::ClassName { class_name, .. } if class_name == "<circle>")
        ));
        assert!(matches!(
            &arms[0].body.result,
            Expr::SlotRead { receiver, .. }
                if matches!(receiver.as_ref(), Expr::Call { callee, .. } if callee == "as")
        ));
    }

    #[test]
    fn lowers_classes_generics_methods_make_and_slot_reads() {
        let tree = parse(
            "define class <circle> (<object>)\n  slot radius :: <integer>, required-init-keyword: radius:;\n  slot valid? :: <boolean>, init-keyword: enabled?:;\n  constant slot cached :: <integer>, init-value: 5;\nend;\n\
             define generic area(x :: <object>) => <integer>;\n\
             define method area(c :: <circle>) => <integer>\n  c.radius * c.radius\nend;\n\
             define function main()\n  area(make(<circle>, radius: 10, enabled?: #t))\nend;",
        );
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());
        assert_eq!(module.classes[0].name, "<circle>");
        assert_eq!(module.classes[0].superclass.as_deref(), Some("<object>"));
        assert_eq!(module.classes[0].slots[0].name, "radius");
        assert_eq!(
            module.classes[0].slots[0]
                .type_annotation
                .as_ref()
                .and_then(TypeExpr::name),
            Some("<integer>")
        );
        assert_eq!(
            module.classes[0].slots[0].init_keyword.as_deref(),
            Some("radius")
        );
        assert!(module.classes[0].slots[0].required_init_keyword);
        assert_eq!(
            module.classes[0].slots[0].allocation,
            SlotAllocation::Instance
        );
        assert_eq!(
            module.classes[0].slots[0].mutability,
            SlotMutability::Mutable
        );
        assert!(module.classes[0].slots[0].init.is_none());
        assert_eq!(module.classes[0].slots[1].name, "valid?");
        assert_eq!(
            module.classes[0].slots[1]
                .type_annotation
                .as_ref()
                .and_then(TypeExpr::name),
            Some("<boolean>")
        );
        assert_eq!(
            module.classes[0].slots[1].init_keyword.as_deref(),
            Some("enabled?")
        );
        assert!(!module.classes[0].slots[1].required_init_keyword);
        assert_eq!(module.classes[0].slots[2].name, "cached");
        assert_eq!(
            module.classes[0].slots[2].mutability,
            SlotMutability::Constant
        );
        assert!(matches!(
            &module.classes[0].slots[2].init,
            Some(SlotInit {
                kind: SlotInitKind::Value,
                value: Expr::Number { value: 5, .. },
                ..
            })
        ));
        assert_eq!(module.generics[0].name, "area");
        assert_eq!(module.generics[0].params[0].name, "x");
        assert_eq!(
            module.generics[0].params[0]
                .type_annotation
                .as_ref()
                .map(ToString::to_string),
            Some("<object>".into())
        );
        assert_eq!(
            module.generics[0]
                .return_type
                .as_ref()
                .and_then(|annotation| annotation.values.first())
                .map(ToString::to_string),
            Some("<integer>".into())
        );
        assert_eq!(module.methods[0].name, "area");
        assert_eq!(
            module.methods[0].params[0]
                .specializer
                .as_ref()
                .and_then(TypeExpr::name),
            Some("<circle>")
        );
        assert_eq!(
            module.methods[0]
                .return_type
                .as_ref()
                .and_then(|annotation| annotation.values.first())
                .map(ToString::to_string),
            Some("<integer>".into())
        );
        assert!(matches!(module.methods[0].body.result, Expr::Binary { .. }));
        let Expr::Call { args, .. } = &module.functions[0].body.result else {
            panic!("expected area call");
        };
        // `make` is a call of its name, which sem resolves.
        assert!(matches!(
            &args[0],
            Expr::Call { callee, args, keywords, .. } if callee == "make"
                && matches!(&args[0], Expr::ClassName { class_name, .. } if class_name == "<circle>")
                && keywords.len() == 2
        ));
    }

    #[test]
    fn lowers_select_targets_tests_and_keys() {
        let tree = parse(
            "define function f(x, by)\n  select (x by by) 1, 2 => 0; otherwise => 1 end\nend;\n\
             define function g(x)\n  select (x) #a => 0 end\nend;",
        );
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());

        let Expr::Select {
            target,
            test,
            arms,
            otherwise,
            ..
        } = &module.functions[0].body.result
        else {
            panic!("expected select");
        };
        assert!(matches!(target.as_ref(), Expr::Name { name, .. } if name == "x"));
        assert!(matches!(test.as_deref(), Some(Expr::Name { name, .. }) if name == "by"));
        assert_eq!(arms.len(), 1);
        assert!(matches!(
            arms[0].keys.as_slice(),
            [Expr::Number { value: 1, .. }, Expr::Number { value: 2, .. }]
        ));
        assert!(otherwise.is_some());

        assert!(matches!(
            &module.functions[1].body.result,
            Expr::Select { test: None, arms, otherwise: None, .. }
                if matches!(arms[0].keys.as_slice(), [Expr::Symbol { .. }])
        ));
    }

    #[test]
    fn lowers_elseif_unless_and_case_arms() {
        let tree = parse(
            "define function f(x)\n  if (x < 0) 0 elseif (x = 0) let y = 1; y else 2 end\nend;\n\
             define function g(x)\n  unless (x < 0) x end\nend;\n\
             define function h(x)\n  case x < 0 => 0; x = 0 => 1; otherwise => 2 end\nend;\n\
             define function k(x)\n  case x < 0 => 0 end\nend;",
        );
        let module = lower(&tree);
        assert_eq!(module.diagnostics, Vec::new());

        let Expr::If {
            arms, else_body, ..
        } = &module.functions[0].body.result
        else {
            panic!("expected if");
        };
        assert_eq!(arms.len(), 2);
        assert_eq!(arms[1].body.lets().count(), 1);
        assert_eq!(&tree.source[arms[1].span.start..][..6], "elseif");
        assert!(matches!(
            else_body.as_deref().map(|body| &body.result),
            Some(Expr::Number { value: 2, .. })
        ));

        assert!(matches!(
            &module.functions[1].body.result,
            Expr::Unless { body, .. } if matches!(body.result, Expr::Name { .. })
        ));

        let Expr::Case {
            arms, otherwise, ..
        } = &module.functions[2].body.result
        else {
            panic!("expected case");
        };
        assert_eq!(arms.len(), 2);
        assert!(matches!(
            arms[1].test,
            Expr::Compare {
                op: CompareOp::Eq,
                ..
            }
        ));
        assert!(otherwise.is_some());

        assert!(matches!(
            &module.functions[3].body.result,
            Expr::Case { arms, otherwise: None, .. } if arms.len() == 1
        ));
    }

    #[test]
    fn lowers_booleans_comparisons_and_if() {
        let tree = parse("define function main(x)\n  if (x < 0) #f else x >= 10 end\nend;");
        let module = lower(&tree);

        assert_eq!(module.diagnostics, Vec::new());
        let Expr::If {
            arms, else_body, ..
        } = &module.functions[0].body.result
        else {
            panic!("expected if expression");
        };
        let [arm] = arms.as_slice() else {
            panic!("expected one arm");
        };
        assert!(matches!(
            arm.test,
            Expr::Compare {
                op: CompareOp::Lt,
                ..
            }
        ));
        assert!(matches!(arm.body.result, Expr::Bool { value: false, .. }));
        assert!(matches!(
            else_body.as_deref().map(|body| &body.result),
            Some(Expr::Compare {
                op: CompareOp::Ge,
                ..
            })
        ));
    }

    #[test]
    fn lowers_signal_handle_and_restart() {
        let tree = parse(
            "define function main()\n  handle signal(make(<bad>, fallback: 0)) with restart e :: <bad> e.fallback end\nend;",
        );
        let module = lower(&tree);

        assert_eq!(module.diagnostics, Vec::new());
        let Expr::Handle { body, restart, .. } = &module.functions[0].body.result else {
            panic!("expected handle expression");
        };
        assert_eq!(restart.class_name, "<bad>");
        assert_eq!(restart.condition_name.as_deref(), Some("e"));
        assert!(matches!(
            restart.body.as_ref(),
            Expr::SlotRead { receiver, slot, .. }
                if slot == "fallback" && matches!(receiver.as_ref(), Expr::Name { name, .. } if name == "e")
        ));
        assert!(matches!(
            body.as_ref(),
            Expr::Call { callee, args, .. } if callee == "signal"
                && matches!(
                    &args[0],
                    Expr::Call { callee, args, .. } if callee == "make"
                        && matches!(&args[0], Expr::ClassName { class_name, .. } if class_name == "<bad>")
                )
        ));
    }

    #[test]
    fn syntax_and_ast_definition_ids_survive_whitespace_edits() {
        let source_file = SourceFileId::from_path("examples/main.loko");
        let before_tree = parse_file(source_file, "define function main()\n  40 + 2\nend;");
        let edited_tree = parse_file(
            source_file,
            "\n// comment before the same definition\n\
             define   function   main(  )\n  40   +   2\nend;",
        );
        let before_syntax = before_tree
            .root
            .child_nodes(syntax::CstKind::Function)
            .next()
            .expect("function syntax should exist")
            .id;
        let edited_syntax = edited_tree
            .root
            .child_nodes(syntax::CstKind::Function)
            .next()
            .expect("edited function syntax should exist")
            .id;
        assert_eq!(before_syntax, edited_syntax);

        let before = lower(&before_tree);
        let edited = lower(&edited_tree);
        assert_eq!(before.source_file, source_file);
        assert_eq!(before.functions[0].id, edited.functions[0].id);
        assert_eq!(
            before.functions[0].definition,
            edited.functions[0].definition
        );
    }
}
