//! Generate a Rust parser for a fixed grammar at build time.
#![doc = include_str!("../doc/codegen.md")]

pub use crate::selectors::emit as selectors;
mod bindings;
pub use bindings::{bindings, views, views_from};
mod document;
pub use document::{document, document_roots};
mod driver;
mod link;
mod roots;
mod typed;
pub use typed::typed_parser;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    vec::Vec,
};
use core::fmt::{self, Write};
use link::{Key, Rule, Rules};

use crate::grammar::{
    ResolvedRule,
    program::{Guard, Op, Terminal},
};
use crate::{DeclarationId, Grammar, RuleShape, TriviaMode, TriviaPolicy};

/// Why a parser or syntax view could not be generated.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GenerateError {
    /// The embedded document grammar could not be compiled.
    Grammar(String),
    /// Assign the selector fallback function in the target crate.
    SelectorFallback,
    /// No rules were requested.
    EmptyRoots,
    /// Two grammar names would produce the same Rust identifier.
    NameConflict {
        /// First name in the input.
        first: String,
        /// Conflicting name.
        second: String,
    },
    /// No rule has this name.
    UnknownRoot(String),
    /// A reachable rule needs an operation the generator cannot emit.
    Unsupported {
        /// Enclosing rule.
        rule: String,
        /// Unsupported grammar construct.
        construct: &'static str,
    },
}

impl fmt::Display for GenerateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Grammar(message) => f.write_str(message),
            Self::SelectorFallback => f.write_str("attach selector fallback after generation"),
            Self::EmptyRoots => write!(f, "expected at least one rule"),
            Self::NameConflict { first, second } => write!(
                f,
                "{first:?} and {second:?} produce the same Rust identifier"
            ),
            Self::UnknownRoot(root) => write!(f, "unknown root rule {root:?}"),
            Self::Unsupported { rule, construct } => {
                write!(f, "cannot generate rule {rule:?} with {construct}")
            }
        }
    }
}
impl core::error::Error for GenerateError {}

/// Emit a Rust module with `parse` and `reduce` functions using the effective
/// declarations reachable from `root`. Names and labels have static lifetimes.
/// Generated code needs `arbeto` under its usual crate name.
/// Use [`parser_roots`] to share code across several entry rules or
/// [`parser_with_reductions`] to generate callbacks for a subset of rules.
///
/// Supports consuming recursion, literals, classes, sequences, ordered
/// choices, cuts, labels, bindings, lookahead, optional operands and repetitions.
/// Rule applications can pass rule names, literal or class terminals and
/// forwarded parameters. A cut on such an argument (for example,
/// `pair<^word>`) commits the choice where the parameter matches.
/// The entry rule itself must take no arguments.
/// Generation stops after 4096 distinct specializations.
///
/// Custom trivia rules can use recursive helpers for nested comments and
/// `until` delimiters for flat comments. Automatic skipping is suspended
/// inside trivia.
///
/// Direct left recursion works for ordinary nodes and tokens with a
/// top-level choice, as in `` sum = lhs:sum `+` rhs:number | number ``.
/// Put recursive alternatives before the base case. The generator rejects
/// nested left-recursive choices, left-recursive `inline` and `collapse`
/// rules and a left-recursive trivia entry rule. Re-entering an
/// active rule at the same byte reports [`crate::ReduceError::Cycle`].
///
/// The generated `parse` function takes a source string and byte offset.
/// It returns a lossless [`crate::Parse`] for complete input or a
/// [`crate::ReduceError`] with an uninhabited output error. Use
/// `parse_with_limit` to supply a work allowance as a third argument.
/// Syntax storage is allocated only when you request a tree.
///
/// Reductions with up to 64 statically bounded calls use direct Rust
/// functions without parser heap allocation. Recursion and deeper chains
/// use a loop with growable stacks of active calls and backtracking points.
/// No grammar is compiled at parse time. Reducers manage their own storage.
///
/// For repeated inputs, create `Parser::default()` in the generated module
/// and call its methods to reuse stack and tree scratch capacity. Use
/// `Parser::parse_scoped(source, offset, |parsed| ...)` when you only need
/// the tree during the callback. The parser borrows no input between calls.
/// Dropping it releases all retained capacity.
///
/// Both `reduce` and `reduce_with_limit` return the work spent or a
/// [`crate::ReduceError`]. The latter takes a fourth argument, the work
/// allowance. Instruction counts and mismatch hints can differ from the
/// interpreter. Errors restore the reducer's original mark.
///
/// Use `parse_with_limits`, `reduce_with_limits` or `reduce_prefix_with_limits`
/// with `arbeto::ParseLimits` as the last argument to bound both work and
/// the number of simultaneously open `nest` groups. See the
/// [guide](self#limit-nested-groups) for cancellation and rollback.
///
/// To consume one record at a time, use `reduce_prefix` or
/// `reduce_prefix_with_limit` with `&mut &'s str` as the first argument.
/// Success advances the slice past leading trivia and one root match,
/// leaving trailing trivia untouched. A root matching zero bytes gives
/// `NoMatch`. Failure leaves the slice and earlier output intact. Pass
/// the current absolute byte offset on every call. Use `reduce_prefix_with_budget`
/// with the same [`crate::WorkBudget`] to charge retries and multiple records.
pub fn parser(grammar: &Grammar<'_>, root: &str) -> Result<String, GenerateError> {
    parser_with_reductions(grammar, root, |_| true)
}

/// Generate a parser that calls [`Reducer::finish`](crate::Reducer::finish)
/// only for selected rule names.
///
/// The predicate runs at generation time. It applies to every `reduce`
/// entry point, including prefix parsing. Skipping a rule leaves its
/// children's reductions in place. The parent's `from` mark still precedes
/// all its selected descendants. Token interiors remain opaque. The root is
/// filtered like any other rule. Lossless parsing is unaffected.
///
/// Use [`parser`] when a module serves reducers with different needs.
///
/// ```rust
/// use arbeto::{Grammar, codegen};
///
/// let grammar = Grammar::compile("
///     rule vector = number number number
///     rule number token = [0-9]+
/// ")?;
/// let rust = codegen::parser_with_reductions(&grammar, "vector", |name| name == "number")?;
/// # Ok::<(), Box<dyn core::error::Error>>(())
/// ```
///
/// # Errors
///
/// Returns the same grammar and entry point errors as [`parser`].
pub fn parser_with_reductions(
    grammar: &Grammar<'_>,
    root: &str,
    keep: impl Fn(&str) -> bool,
) -> Result<String, GenerateError> {
    generate(grammar, &[root], Interface::Single, keep)
}

/// Emit one parser with several entry rules and a shared rule graph.
///
/// Pass the generated `Root` as the first argument of every parse and
/// reduction call, for example `parser.parse(Root::StmtList, text, 0)`.
/// [`parser`] describes the supported grammar features and methods.
/// `Root::name()` returns the grammar spelling for runtime diagnostics.
///
/// # Errors
///
/// Supply at least one rule. Names must form distinct Rust variants after
/// capitalizing the first letter of each hyphen or underscore separated
/// part. Only ASCII letters and digits are supported within parts.
/// Every requested entry must satisfy the same checks as [`parser`].
pub fn parser_roots(grammar: &Grammar<'_>, roots: &[&str]) -> Result<String, GenerateError> {
    parser_roots_with_reductions(grammar, roots, |_| true)
}

/// Generate a [multi-root parser](parser_roots) with one reduction filter
/// shared by all entries. As in [`parser_with_reductions`], the predicate
/// runs at build time and never affects the syntax tree.
///
/// # Errors
///
/// Returns the same grammar and entry errors as [`parser_roots`].
pub fn parser_roots_with_reductions(
    grammar: &Grammar<'_>,
    roots: &[&str],
    keep: impl Fn(&str) -> bool,
) -> Result<String, GenerateError> {
    generate(grammar, roots, Interface::Roots, keep)
}

enum Interface {
    Single,
    Roots,
    Typed,
}

fn generate(
    grammar: &Grammar<'_>,
    names: &[&str],
    interface: Interface,
    keep: impl Fn(&str) -> bool,
) -> Result<String, GenerateError> {
    let mut targets = Vec::new();
    for &name in names {
        targets.push(
            grammar
                .resolve_rule(name)
                .ok_or_else(|| GenerateError::UnknownRoot(name.into()))?,
        );
    }
    let entries: Vec<_> = targets.iter().map(|t| Key::Plain(t.id)).collect();
    let mut rules = link::link(grammar, targets)?;
    for rule in rules.values_mut() {
        rule.reduce = keep(rule.target.rule.name);
    }
    let mut output = String::from(
        "// Generated by arbeto. Regenerate from the grammar.\n\
         use ::arbeto::{ReduceError, __generated::{Output, State, Step}};\n",
    );
    let (reducer, adapt) = match interface {
        Interface::Typed => {
            typed::emit(&mut output, &rules)?;
            ("Reducer<'s>", "let out = &mut Adapter(out);")
        }
        _ => ("::arbeto::Reducer<'static, 's>", ""),
    };
    let (trivia_field, trivia) =
        if rules.values().any(|rule| rule.skip) && emit_skip(&mut output, grammar)? {
            (
                "trivia: ::arbeto::__generated::Stack,",
                "Some(&mut self.trivia)",
            )
        } else {
            ("", "None")
        };
    let shared = rules.values().any(|r| r.replay.is_some());
    let (storage, replay) = if shared {
        (
            "reductions: ::arbeto::__generated::Reductions,",
            "out.supports_replay().then_some(&mut self.reductions)",
        )
    } else {
        ("", "None")
    };
    let resumable = rules.values().any(|r| r.entry.is_some());
    let fields = match (resumable, shared) {
        (false, _) => "",
        (true, true) => "stack: ::arbeto::__generated::Stack<true>,",
        (true, false) => "stack: ::arbeto::__generated::Stack,",
    };
    let (root_arg, pass_root, skip, call) = if !matches!(interface, Interface::Single) {
        roots::emit(&mut output, &rules, &entries, resumable, shared)?;
        let stack = if resumable { ", &mut self.stack" } else { "" };
        (
            "root: Root, ",
            "root, ",
            "|s| root.skip(s)",
            alloc::format!("root.start(s{stack})"),
        )
    } else {
        let rule = &rules[&entries[0]];
        let skip = if rule.skip { "skip" } else { "|_| Ok(())" };
        ("", "", skip, roots::call(rule, "&mut self.stack", shared))
    };
    writeln!(
        output,
        "
/// Reuse parsing storage across inputs. Dropping the parser frees its buffers.
#[derive(Default)]
pub struct Parser {{ tree: ::arbeto::__generated::Tree, {fields} {storage} {trivia_field} }}"
    )
    .unwrap();
    let names = &grammar.symbols().names;
    let size = grammar.symbols().kinds.len();
    let decl = grammar.symbols().declarations;
    let limits = [
        (
            "",
            "",
            "",
            "::arbeto::ParseLimits::default()",
            "None",
            "the default limits",
        ),
        (
            "_with_limits",
            ", limits: ::arbeto::ParseLimits",
            ", limits",
            "limits",
            "None",
            "independent work and nesting limits",
        ),
        (
            "_with_budget",
            ", limits: ::arbeto::ParseLimits, work: &::arbeto::WorkBudget<'_>",
            ", limits, work",
            "limits",
            "Some(work)",
            "per-call limits and a shared operation budget",
        ),
        (
            "_with_limit",
            ", limit: usize",
            ", limit",
            "::arbeto::ParseLimits::default().with_work(limit)",
            "None",
            "an explicit work allowance",
        ),
    ];
    writeln!(output, r#"
#[allow(dead_code, reason = "consumers choose which parser entry points to use")]
impl Parser {{
    fn match_tree(&mut self, {root_arg}mut source: &str, offset: usize, limits: (::arbeto::ParseLimits, Option<&::arbeto::WorkBudget<'_>>))
        -> Result<(), ReduceError<::core::convert::Infallible>>
    {{
        const NAMES: &[&str] = &{names:?};
        static KINDS: [::arbeto::SyntaxKind<'static>; {size}] =
            ::arbeto::__generated::Tree::kinds(NAMES, {decl});
        self.tree.start(NAMES, &KINDS);
        let (limits, work) = limits;
        if let Some(work) = work {{
            let out = &mut ::arbeto::__generated::Metered(&mut self.tree, work);
            State::run::<false>(&mut source, offset, out, (None, {trivia}), limits, {skip}, |s| {call})?;
        }} else {{
            State::run::<false>(&mut source, offset, &mut self.tree, (None, {trivia}), limits, {skip}, |s| {call})?;
        }}
        Ok(())
    }}

    /// Inspect a complete tree and reuse its storage after the callback.
    /// The result can borrow source text, but cannot keep syntax nodes.
    /// On failure the callback does not run.
    pub fn parse_scoped<'s, T>(&mut self, {root_arg}source: &'s str, offset: usize,
        inspect: impl FnOnce(&::arbeto::Parse<'static, 's>) -> T)
        -> Result<T, ReduceError<::core::convert::Infallible>>
    {{
        self.parse_scoped_with_limits({pass_root}source, offset, ::arbeto::ParseLimits::default(), inspect)
    }}

    /// Inspect a successful parse under the supplied work and nesting limits.
    pub fn parse_scoped_with_limits<'s, T>(&mut self, {root_arg}source: &'s str, offset: usize,
        limits: ::arbeto::ParseLimits, inspect: impl FnOnce(&::arbeto::Parse<'static, 's>) -> T)
        -> Result<T, ReduceError<::core::convert::Infallible>>
    {{
        self.match_tree({pass_root}source, offset, (limits, None))?;
        Ok(self.tree.scoped(source, offset, inspect))
    }}
}}"#).unwrap();
    for (suffix, arg, _, budget, work, kind) in limits {
        writeln!(
            output,
            r#"
/// Parse a complete source region into a lossless tree with {kind}.
#[allow(dead_code, reason = "consumers choose which parser entry points to use")]
pub fn parse{suffix}<'s>({root_arg}source: &'s str, offset: usize{arg})
    -> Result<::arbeto::Parse<'static, 's>, ReduceError<::core::convert::Infallible>>
{{
    let mut parser = Parser::default();
    parser.match_tree({pass_root}source, offset, ({budget}, {work}))?;
    Ok(parser.tree.into_parse(source, offset))
}}

#[allow(dead_code, reason = "consumers choose which parser entry points to use")]
impl Parser {{
    /// Parse a complete source region with {kind}, reusing the parser's stack.
    pub fn parse{suffix}<'s>(&mut self, {root_arg}source: &'s str, offset: usize{arg})
        -> Result<::arbeto::Parse<'static, 's>, ReduceError<::core::convert::Infallible>>
    {{
        self.match_tree({pass_root}source, offset, ({budget}, {work}))?;
        Ok(self.tree.finish(source, offset))
    }}
}}"#
        )
        .unwrap();
    }
    for (suffix, cursor, description) in [
        ("", "&mut source", "Reduce a complete region"),
        (
            "_prefix",
            "source",
            "Consume a nonempty prefix and advance the slice only on success",
        ),
    ] {
        let prefix = !suffix.is_empty();
        let input = if prefix { "&mut &'s str" } else { "&'s str" };
        let binding = if prefix { "" } else { "mut " };
        for (limit, arg, pass, budget, _, kind) in limits {
            let name = alloc::format!("reduce{suffix}{limit}");
            let metered = if limit == "_with_budget" {
                "let out = &mut ::arbeto::__generated::Metered(out, work);"
            } else {
                ""
            };
            let args = alloc::format!("source: {input}, offset: usize, out: &mut R{arg}");
            writeln!(output, r#"
/// {description} with {kind}.
#[allow(dead_code, reason = "consumers choose which parser entry points to use")]
pub fn {name}<'s, R: {reducer}>({root_arg}{args})
    -> Result<usize, ReduceError<R::Error>>
{{
    Parser::default().{name}({pass_root}source, offset, out{pass})
}}

#[allow(dead_code, reason = "consumers choose which parser entry points to use")]
impl Parser {{
    /// {description} with {kind}.
    pub fn {name}<'s, R: {reducer}>(&mut self, {root_arg}{binding}{args})
        -> Result<usize, ReduceError<R::Error>>
    {{
        let replay = {replay};
        {adapt}
        {metered}
        State::run::<{prefix}>({cursor}, offset, out, (replay, {trivia}), {budget}, {skip}, |s| {call})
    }}
}}"#).unwrap();
        }
    }
    for rule in rules.values().filter(|rule| rule.entry.is_none()) {
        rule.direct(&mut output, &rules, false);
    }
    if resumable {
        driver::emit(&mut output, &rules, None, shared);
    }
    Ok(output)
}

fn type_name(name: &str) -> Result<String, GenerateError> {
    let mut ident = String::new();
    for part in name.split(['-', '_']) {
        let mut chars = part.chars();
        if let Some(c) = chars.next() {
            ident.push(c.to_ascii_uppercase());
            ident.extend(chars);
        }
    }
    if !ident.starts_with(|c: char| c.is_ascii_alphabetic())
        || !ident.bytes().all(|b| b.is_ascii_alphanumeric())
        || ident == "Self"
    {
        return Err(unsupported(name, "invalid Rust type or variant name"));
    }
    Ok(ident)
}

fn register(
    used: &mut BTreeMap<String, String>,
    ident: &str,
    source: &str,
) -> Result<(), GenerateError> {
    if let Some(first) = used.insert(ident.into(), source.into()) {
        return Err(GenerateError::NameConflict {
            first,
            second: source.into(),
        });
    }
    Ok(())
}

fn unsupported(rule: &str, construct: &'static str) -> GenerateError {
    GenerateError::Unsupported {
        rule: rule.to_string(),
        construct,
    }
}

fn skips(grammar: &Grammar<'_>, target: &ResolvedRule<'_, '_>) -> bool {
    grammar.trivia_policy() != TriviaPolicy::None && target.rule.trivia != TriviaMode::Raw
}

// Return whether the generated parser needs a second continuation stack.
fn emit_skip(output: &mut String, grammar: &Grammar<'_>) -> Result<bool, GenerateError> {
    let mut recursive = false;
    writeln!(
        output,
        "
#[inline]
#[allow(dead_code, reason = \"raw entry rules can bypass trivia\")]
fn skip<'s, R: Output<'s>>(s: &mut State<'_, 's, R>) -> Step<R::Error> {{"
    )
    .unwrap();
    if let TriviaPolicy::Rule(name) = grammar.trivia_policy() {
        let root = grammar
            .resolve_rule(name)
            .ok_or_else(|| unsupported(name, "unresolved trivia"))?;
        let root_id = root.id;
        let id = root_id.0;
        let mut pieces = link::link(grammar, [root])?;
        if pieces[&Key::Plain(root_id)].growth.is_some() {
            return Err(unsupported(name, "left-recursive trivia root"));
        }
        // A helper may also be called normally. Give the raw versions
        // their own scope so they never re-enter automatic skipping.
        for piece in pieces.values_mut() {
            piece.skip = false;
            piece.replay = None;
        }
        for piece in pieces.values().filter(|p| p.entry.is_none()) {
            piece.direct(output, &pieces, piece.target.id.0 == id);
        }
        let first = grammar.trivia_first().0;
        if let Some(entry) = pieces[&Key::Plain(root_id)].entry {
            recursive = true;
            driver::emit(output, &pieces, Some(root_id), false);
            let branch = pieces[&Key::Plain(root_id)].opening == RuleShape::Node;
            writeln!(output, "    s.skip_recursive({first}, |s, emit, stack| s.drive::<{branch}, false>(stack, {entry}, emit, resume))").unwrap();
        } else {
            writeln!(output, "    s.skip_rule({first}, |s| rule_{id}(s, false))").unwrap();
        }
    } else {
        writeln!(
            output,
            "    s.skip({}, {})",
            grammar.symbols().id("whitespace"),
            grammar.symbols().id("comment")
        )
        .unwrap();
    }
    output.push_str("}\n");
    Ok(recursive)
}

impl Rule<'_, '_> {
    fn origin(&self, index: usize) -> String {
        let (id, needs_node) = self.target.branch(index);
        let shape = match link::shape(self.key, &self.target) {
            RuleShape::Token => RuleShape::Token,
            _ if needs_node => RuleShape::Node,
            shape => shape,
        };
        alloc::format!(
            "({}, {}, ::arbeto::RuleShape::{shape:?})",
            id.declaration.0,
            id.index
        )
    }

    fn skips_literals(&self) -> bool {
        self.skip && !self.target.rule.trivia.raw_body()
    }

    // Test before allocating a retry point. Call masks already include
    // possible trivia. A literal can only inspect the current byte when
    // there is no implicit skip before it.
    fn guard(&self, pc: usize) -> Option<u128> {
        if let Some(site) = self.calls.get(&pc) {
            return (site.first != crate::grammar::First::ANY).then_some(site.first.0);
        }
        let (program, op) = self.instruction(pc);
        if !self.skips_literals()
            && let Op::Match(index) = op
            && let (Terminal::Literal(lit), _) = program.terminal(index)
            && let Some(&b) = lit.as_bytes().first()
            && b.is_ascii()
        {
            return Some(1u128 << b);
        }
        None
    }

    fn visible(&self) -> &'static str {
        if self.target.rule.shape == RuleShape::Token {
            "false"
        } else if self.entry.is_some() {
            "stack.emit()"
        } else {
            "emit"
        }
    }

    // Both backends emit identical terminals and calls to bounded leaves.
    // A suspended call delegates only the transfer of control to the driver.
    fn operand(&self, code: &mut Body, rules: &Rules<'_, '_>, pc: &mut usize) -> bool {
        let (_, def) = self.target.program();
        let (program, op) = self.instruction(*pc);
        let clean = *pc == def.body.start && self.skip;
        if let Some(offset) = self.cuts.get(pc) {
            if self.entry.is_some() {
                code.line(format_args!("stack.cut({offset});"));
            } else {
                code.line("*_cut = true;");
            }
        }
        match op {
            Op::Branch(_) | Op::Cut(_) => {}
            Op::Enter(width) if self.entry.is_some() => {
                code.line(format_args!("stack.enter(s, {width})?;"))
            }
            Op::Leave if self.entry.is_some() => code.line("stack.close(s);"),
            Op::Enter(width) => code.open(format_args!("s.nested({width}, |s| {{")),
            Op::Leave => {
                code.line("Ok(())");
                code.close("})?;");
            }
            Op::Call(_) | Op::Apply(_) => {
                let id = self.calls[pc].id;
                let child = &rules[&id];
                if !clean && child.skip {
                    code.line("skip(s)?;");
                }
                if child.entry.is_some() {
                    return false;
                }
                code.line(format_args!("rule_{id}(s, {})?;", self.visible()));
            }
            Op::Match(index) => {
                let (terminal, class) = program.terminal(index);
                let emit = self.visible();
                match terminal {
                    Terminal::Literal(text) | Terminal::Caseless(text) => {
                        if !clean && self.skips_literals() {
                            code.line("skip(s)?;");
                        }
                        let caseless = matches!(terminal, Terminal::Caseless(_));
                        code.line(format_args!(
                            "s.literal({text:?}, {caseless}, {emit}, {})?;",
                            self.symbols.id(text)
                        ));
                    }
                    Terminal::Class(value) => {
                        code.class(class.unwrap(), self.symbols.id(value), emit, false, true)
                    }
                    Terminal::Until(delimiter) => code.line(format_args!(
                        "s.until({delimiter:?}, {emit}, {})?;",
                        self.symbols.id(delimiter)
                    )),
                }
            }
            Op::Run(guard) => {
                // A token hides its children, so a raw helper matching
                // one character can share the same scanner as a class.
                let (program, i) = match program.op(*pc + 1) {
                    Op::Match(i) => (program, i),
                    Op::Call(_) if self.target.rule.shape == RuleShape::Token => {
                        let child = &rules[&self.calls[&(*pc + 1)].id];
                        let (program, def) = child.target.program();
                        if child.skip
                            || !child.target.rule.excluded_text.is_empty()
                            || def.body.len() != 1
                        {
                            return false;
                        }
                        let Op::Match(i) = program.op(def.body.start) else {
                            return false;
                        };
                        (program, i)
                    }
                    _ => return false,
                };
                let (Terminal::Class(value), Some(class)) = program.terminal(i) else {
                    return false;
                };
                code.class(
                    class,
                    self.symbols.id(value),
                    self.visible(),
                    true,
                    matches!(guard, Guard::Required),
                );
                *pc += 2;
            }
            _ => return false,
        }
        *pc = self.next(*pc);
        true
    }

    fn direct(&self, output: &mut String, rules: &Rules<'_, '_>, trivia: bool) {
        let target = &self.target;
        let name = target.rule.name;
        let (program, def) = target.program();
        let id = self.key;
        let initial = self.origin(0);
        let open = if self.opening == RuleShape::Node {
            "emit"
        } else {
            "false"
        };
        let keep = match (self.opening == RuleShape::Inline, self.reduce) {
            (false, true) => Some("emit"),
            (false, false) => Some("emit && R::SYNTAX"),
            (true, true) => Some("emit && !R::SYNTAX"),
            (true, false) => None,
        };
        let header = alloc::format!(
            r#"
#[inline]
#[allow(dead_code, unused_mut, unused_assignments, unused_labels, unused_variables,
    reason = "rule shapes share a template and use different locals and labels")]
fn rule_{id}<'s, R: Output<'s>>(s: &mut State<'_, 's, R>, emit: bool) -> Step<R::Error> {{
    s.charge(1)?;
    let mark = s.open({open});
    let mut origin = {initial};
    let mut label: Option<&'static (usize, &'static str)> = None;
"#
        );
        let mut code = Body {
            text: header,
            indent: 1,
        };
        // A required checkpoint can introduce a capture or the first
        // iteration of a plus. Repeat points back to the operand's start.
        let repeats: BTreeSet<_> = def
            .body
            .clone()
            .filter_map(|pc| match program.op(pc) {
                Op::Repeat(start) => Some(start),
                _ => None,
            })
            .collect();
        let mut guarded_ends = Vec::new();
        let mut choices = Vec::new();
        let mut pc = def.body.start;
        while pc < def.body.end {
            let op = program.op(pc);
            if self.operand(&mut code, rules, &mut pc) {
                continue;
            }
            pc += 1;
            // An impossible first byte makes ! succeed without probing
            // its operand. As with ? and *, resume after the whole group.
            if let Op::Try(Guard::Optional(end) | Guard::Negative(end))
            | Op::Run(Guard::Optional(end)) = op
                && let Some(mask) = self.guard(pc)
            {
                code.open(format_args!("if s.allows({mask}) {{"));
                guarded_ends.push(end);
            }
            match op {
                Op::Choice => {
                    choices.push((pc, false));
                    code.open(format_args!("'choice_{pc}: {{"));
                }
                Op::TryCall { .. } | Op::Try(Guard::Retry(_)) => {
                    // The fused instruction is followed by its original
                    // call. Emit it once, inside the speculative arm.
                    choices.last_mut().unwrap().1 = true;
                    let attempt = if self.cuts.is_empty() {
                        "s.attempt(|s| {"
                    } else {
                        "s.alternative(|s, _cut| {"
                    };
                    if let Some(mask) = self.guard(pc) {
                        code.open(format_args!("if s.allows({mask}) && {attempt}"));
                    } else {
                        code.open(format_args!("if {attempt}"));
                    }
                }
                Op::Try(Guard::Last) => choices.last_mut().unwrap().1 = false,
                Op::Commit { branch, .. } => {
                    let &(choice, retry) = choices.last().unwrap();
                    if let Some(branch) = branch {
                        code.line(format_args!("origin = {};", self.origin(branch)));
                    }
                    if retry {
                        code.line("Ok(())");
                        code.close(format_args!("}})? {{ break 'choice_{choice}; }}"));
                    } else {
                        code.close("}");
                        choices.pop();
                    }
                }
                Op::Label(label) => code.line(format_args!(
                    "label = Some(&({}, {label:?}));",
                    self.symbols.id(label)
                )),
                Op::Try(guard) | Op::Run(guard) if repeats.contains(&pc) => {
                    let required = matches!(guard, Guard::Required);
                    code.open(format_args!("s.repeat({required}, |s| {{"));
                }
                Op::Try(Guard::Optional(_)) => code.open("s.attempt(|s| {"),
                Op::Try(guard @ (Guard::Positive | Guard::Negative(_))) => {
                    let positive = matches!(guard, Guard::Positive);
                    code.open(format_args!("s.test({positive}, |s| {{"));
                }
                Op::Accept | Op::Repeat(_) | Op::Test(_) | Op::KeywordBoundary(_) => {
                    code.line("Ok(())");
                    code.close("})?;");
                }
                Op::Try(Guard::Required) => {
                    code.open("{");
                    code.line("let binding = s.mark();");
                }
                Op::Bind(name) => {
                    let emit = if self.reduce { self.visible() } else { "false" };
                    code.line(format_args!(
                        "s.bind(binding, {}, {emit})?;",
                        self.symbols.id(name)
                    ));
                    code.close("}");
                }
                _ => unreachable!("unsupported operations rejected by linking"),
            }
            if guarded_ends.last() == Some(&pc) {
                guarded_ends.pop();
                code.close("}");
            }
        }
        if !target.rule.excluded_text.is_empty() {
            code.line(format_args!(
                "s.exclude(mark, &{:?})?;",
                target.rule.excluded_text
            ));
        }
        if trivia {
            code.line(format_args!(
                "s.finish(mark, {name:?}, origin, label, true)?;"
            ));
        } else if let Some(keep) = keep {
            code.line(format_args!(
                "if {keep} {{ s.finish(mark, {name:?}, origin, label, false)?; }}"
            ));
        }
        code.line("Ok(())");
        code.close("}");
        debug_assert_eq!(code.indent, 0);
        output.push_str(&code.text);
    }
}

#[derive(Default)]
struct Body {
    text: String,
    indent: usize,
}

impl Body {
    fn line(&mut self, line: impl fmt::Display) {
        writeln!(self.text, "{:width$}{line}", "", width = 4 * self.indent).unwrap();
    }

    fn open(&mut self, line: impl fmt::Display) {
        self.line(line);
        self.indent += 1;
    }

    fn close(&mut self, line: impl fmt::Display) {
        self.indent -= 1;
        self.line(line);
    }

    fn class(
        &mut self,
        class: &crate::class::Class,
        value: usize,
        emit: &str,
        run: bool,
        required: bool,
    ) {
        let view = class.view();
        self.line(format_args!(
            "s.class::<{}, {}>(&{:?}, {run}, {required}, {value:?}, {emit})?;",
            view.ascii, view.negated, view.unicode
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reachable_declarations_need_to_be_supported() {
        let grammar = Grammar::compile(
            "
            rule digit = [0-9]
            rule guarded = pair<(`!` `?`)>
            rule pair<x> = x x
            rule root = guarded | digit
        ",
        )
        .unwrap();
        assert!(parser(&grammar, "digit").is_ok());
        assert_eq!(
            parser(&grammar, "root"),
            Err(unsupported("guarded", "compound application arguments"))
        );
        assert_eq!(
            parser(&grammar, "absent"),
            Err(GenerateError::UnknownRoot("absent".into()))
        );
    }

    #[test]
    fn specialization_needs_concrete_arguments() {
        let grammar = Grammar::compile(
            "rule root = pair<(`a` `b`)>
             rule pair<item> = item item",
        )
        .unwrap();
        assert_eq!(
            parser(&grammar, "root"),
            Err(unsupported("root", "compound application arguments"))
        );
        assert_eq!(
            parser(&grammar, "pair"),
            Err(unsupported("pair", "parameters"))
        );
    }

    #[test]
    fn recursive_trivia_only_needs_storage_when_skipping_is_enabled() {
        let grammar = Grammar::compile(
            "
            rule trivia raw = `(` trivia* `)`
            rule raw-item raw = [a]
            rule item = raw-item
        ",
        )
        .unwrap();
        assert!(
            !parser(&grammar, "raw-item")
                .unwrap()
                .contains("skip_recursive")
        );
        assert!(parser(&grammar, "item").unwrap().contains("skip_recursive"));
    }

    #[test]
    fn predictions_before_a_call_include_only_trivia_the_callee_can_skip() {
        let grammar = Grammar::compile(
            "
            rule trivia raw = [_]+
            rule choice raw = word | digit | `!`
            rule word = [a-z]+
            rule digit raw = [0-9]
        ",
        )
        .unwrap();
        let root = grammar.resolve_rule("choice").unwrap();
        let id = root.id;
        let rules = link::link(&grammar, [root]).unwrap();
        let mut sites = rules[&Key::Plain(id)].calls.values();
        let word = sites.next().unwrap().first;
        let digit = sites.next().unwrap().first;
        assert!(word.allows(b"_abc"));
        assert!(word.allows(b"abc"));
        assert!(!word.allows(b"1"));
        assert!(digit.allows(b"1"));
        assert!(!digit.allows(b"_1"));
    }

    #[test]
    fn bounded_leaves_stay_direct_below_a_recursive_root() {
        let grammar = Grammar::compile(
            "
            rule root = nested
            rule nested = `(` nested `)` | word
            rule word token = [a-z]+
        ",
        )
        .unwrap();
        let rules = link::link(&grammar, [grammar.resolve_rule("root").unwrap()]).unwrap();
        for (name, resumable) in [("root", true), ("nested", true), ("word", false)] {
            let id = grammar.resolve_rule(name).unwrap().id;
            assert_eq!(rules[&Key::Plain(id)].entry.is_some(), resumable);
        }
    }

    #[test]
    fn unsupported_growth_shapes_fail_at_generation() {
        for (source, reason) in [
            (
                "rule expr inline = expr `!` | `?`",
                "inline or collapsing left recursion",
            ),
            (
                "rule expr collapse = expr `!` | `?`",
                "inline or collapsing left recursion",
            ),
            (
                "rule expr = (expr `!` | `?`) #nested | `a`",
                "nested left-recursive choices",
            ),
        ] {
            let grammar = Grammar::compile(source).unwrap();
            assert_eq!(parser(&grammar, "expr"), Err(unsupported("expr", reason)));
        }
    }
}
