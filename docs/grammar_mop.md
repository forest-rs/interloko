# Grammar MOP

Interloko exposes the source-authored base-Loko grammar as read-only grammar
metaobjects inside a selected language environment. It also has staged grammar
extensions that emit structural frontend forms lowered directly into AST
definitions. The `records`, `calculator`, and base-Loko grammars are parsed by
the interpreted grammar path. This is still not a macro system.

## Boundary

`interloko_compiler::grammar_frontend` owns language-environment identity,
grammar metaobjects, grammar-stack resolution, parser invocation, parse
activations, structural staged emissions, and parse provenance.

It explicitly does not own AST lowering, semantic lowering, user grammar
package loading, semantic actions, host code execution, or OMeta/Ohm
compatibility.

## What Is Real Now

The implemented grammar slice has three load-bearing pieces:

- a read-only grammar MOP projection for the source-authored base-Loko grammar;
- language environments that own resolved grammar stacks, activations, and
  provenance;
- a session-owned host registry used as catalog plumbing for available
  environments and staged extensions;
- trusted staged grammar extensions that emit structural frontend forms;
- source-authored staged grammars, `records` and `calculator`, whose grammar
  source is parsed into `RuleExpression` and interpreted over staged regions,
  with explicit staged-region metadata recording the parser driver and oracle
  status.

Those frontend forms are compiler data, not source text. `ast.rs` consumes
staged function and class forms directly when building AST definitions, and the
calculator adapter emits structural expression nodes for integers, names,
calls, and simple arithmetic. Materialized Loko is still carried for reports
and debugging, but it is no longer the semantic input for staged definitions or
staged function bodies.

## Current Records

The frontend selects language environments and staged region grammars through a
host-side `GrammarFrontendRegistry`, but the registry is not the center of the
model. It is a catalog of providers. The active `LanguageEnvironment` is the
object that owns the grammar stack for a compile.

The built-in registry exposes these environment tokens:

```text
base-loko
derived-host
```

Tools use that registry to validate `// grammar:` headers instead of matching
hardcoded strings. `GrammarEnvironmentSelection` is a registry token; callers
can use `GrammarEnvironmentSelection::base_loko()`,
`GrammarEnvironmentSelection::derived_host()`, or
`GrammarFrontendRegistry::builtin().environment_selection(token)`.
Compiler sessions own the registry they compile with, and EOP projection still
exposes the session registry as inspectable plumbing:

```text
grammar-registry:session
registered-grammar-environment:base-loko
registered-grammar-environment:derived-host
staged-grammar-adapter:calculator
staged-grammar-adapter:records
```

The active projection names the selected language environment and its grammar
stack:

```text
language-environment:base-loko  BaseLokoEnvironment
grammar:base-loko               BaseLokoGrammar
```

`BaseLokoGrammar` exposes direct and effective rules from the same compiled
grammar used to match the source.

```text
grammar-rule:base-loko/source-file
grammar-rule:base-loko/class-definition
grammar-rule:base-loko/function-definition
grammar-rule:base-loko/method-definition
grammar-rule:base-loko/expression
effective-grammar-rule:base-loko/function-definition
```

Each direct rule identifies its owner, stable id, expression, structured
source data, grammar resource and declaration span. For example,
`grammar-rule:base-loko/call-expression` points into
`grammars/base_loko.grammar`. Each effective rule records which declaration
won and which previous declaration it replaced.

### Migration for inspection clients

Look up declarations by grammar and rule name. The inventory now follows
the grammar source, including helper rules such as `vector-items`. Base
rules have `SourceAuthored` origin and byte spans in their grammar resource.
Call nodes refer to `call-expression` and argument lists to `argument-list`.

Exhaustive matches on `TokenKind` should handle `LBrace` and `RBrace` as
delimiters. The lexer preserves braces even in environments whose grammar
rejects them.

Existing environment providers can continue to implement `records()`.
Providers that compose grammars can override `prepare()` to supply the
compiled grammar and its matching inspection records together.

Environment and grammar objects expose navigation affordances:

```text
show-grammars         environment or grammar summary
show-direct-rules     direct rules projected by a grammar
show-effective-rules  resolved inherited/overridden rules for a grammar
show-activations      source activations for an environment or grammar
show-grammar-stack    active stack for the compile
show-parse-trace      full parse provenance
show-expression       structured expression for a direct grammar rule
show-parser-shadow    primary/oracle parser shadow report
```

Follow the active environment's grammar stack to inspect direct and
effective rules. Activations connect those rules to the source regions
they parsed and the frontend forms they emitted.

The trusted `derived-host` environment composes two independent extensions
of `base-loko`. The host chooses their order. Each layer edits a different rule.

- `match-form` adds `#match` to `select-expression`. It uses ordinary `select`
  semantics with at least one value clause and an optional `otherwise`.
  The name `match` stays available as an identifier, so `match(x)` is still a call.
- `brace-call` adds `#braces` to `call-expression`. A named call can enclose
  a nonempty argument list in braces. As in `point(x:)`, the argument in
  `point { x: }` is a single keyword symbol.

The [combined example](../corpus/pass/mop/composed_dialect.loko) returns
`42` using the existing lowering for both rules. Run it with
`cargo run -p interloko_corpus -- check corpus/pass/mop`. The activation
belongs to `derived-host`. Inspect the selected direct rules to see which
layer contributed each extension.

### When two layers match the same call

The [overlap test](../crates/interloko_compiler/src/grammar_frontend/dialects.rs)
registers a second interpretation of `count { 1, 2 }` alongside `brace-call`.
This extra layer is only in the test registry.

```text
grammar vector-call extends base-loko
rule call-expression += call-name &`{` argument:vector-expression #packed
rule vector-expression += `{` vector-items `}` #brace-vector
end
```

A later `+=` gets the first attempt. The matched label identifies the
branch. The `argument:` binding tells Loko to pass the captured expression
as one value. The parse tree exposes both `alternative` and `binding`.

| Layers in host order | Winning branch | Equivalent call |
| --- | --- | --- |
| `brace-call`, `vector-call` | `#packed` | `count(#[1, 2])` |
| `vector-call`, `brace-call` | `#braces` | `count(1, 2)` |
| `brace-call`, `vector-call`, `match-form`, `unpacked` | `#braces` | `count(1, 2)` |

The `unpacked` layer declares `grammar unpacked extends vector-call`
and removes the competing branch with `rule call-expression -= packed`.
Inspection preserves that dependency even if the host inserts another
layer between the two. The keyword call in `pick { x: count { 1, 2 } }`
still selects `#braces` in all three cases. Run the example with
`cargo test -p interloko_compiler overlapping_call_layers`.

### Staged adapters

The staged prototype adds:

```text
language-environment:staged-loko  StagedLokoEnvironment
grammar:calculator                CalculatorRegionGrammar extends BaseLokoGrammar
grammar:records                   RecordsRegionGrammar extends BaseLokoGrammar
```

`CalculatorRegionGrammar` is grammar-driven. Its direct rules are loaded from
`crates/interloko_compiler/grammars/calculator.grammar`:

```text
grammar calculator
rule calculator-region = calculator-function*
rule calculator-function = name `=` expression
  => emit-function(name: name, body: expression)
rule expression = term additive-tail*
  => fold-binary(lhs: term, tails: additive-tail*)
rule additive-tail = add-op term => emit-binary-tail(op: add-op, rhs: term)
rule add-op = `+` | `-`
rule term = factor multiplicative-tail*
  => fold-binary(lhs: factor, tails: multiplicative-tail*)
rule multiplicative-tail = mul-op factor
  => emit-binary-tail(op: mul-op, rhs: factor)
rule mul-op = `*` | `/`
rule factor = negative | parenthesized | call | float-literal | number-literal
  | name-ref
rule negative = `-` factor => emit-negate(value: factor)
rule parenthesized = `(` expression `)`
rule float-literal = float => emit-float(value: float)
rule number-literal = number => emit-integer(value: number)
rule name-ref = name => emit-name(name: name)
rule call = name `(` argument-list? `)` => emit-call(callee: name, args: argument-list*)
rule argument-list @list=call-arguments = arg:expression (`,` arg:expression)* => emit-argument-list(items: arg*)
rule name = [A-Za-z_] [A-Za-z0-9_?-]*
rule float raw = [0-9]+ `.` [0-9]+ ([eE] [+-]? [0-9]+)?
  | [0-9]+ [eE] [+-]? [0-9]+
rule number = [0-9]+
end
```

The calculator binds every argument to `arg`, including the first.
For grammars using the former `first` and `rest` arguments, replace them
with `items: arg*` as above and remove the `argument-tail` rule and its
`emit-argument-tail` action.

A frontend metadata directive selects it by name:
`// grammar-activate: calculator`. Later comment-delimited regions are
recognized by the interpreted grammar and converted into structural function
forms through the `emit-function`, expression, call, and left-fold binary
actions. Calculator literals mean what Loko literals mean: `2` is an
`<integer>` and `2.0` or `2e0` is a `<double-float>`, so the same operand-kind
rules apply, and calls reach Loko functions and the float library
(`sqrt(2.0)`). Rust still implements those safe action primitives and
calculator-specific validation, but it is no longer a duplicate recognizer, a
hidden token parser, or a bespoke expression-tree walker.

`RecordsRegionGrammar` is also grammar-driven. Its direct rules are loaded from
`crates/interloko_compiler/grammars/records.grammar`:

```text
grammar records
rule records-region = record-definition*
rule record-definition = `record` record-name record-field* `end`
  => emit-class(name: record-name, superclass: "<object>", slots: record-field*)
rule record-name = type-name | identifier
rule record-field = field-name `:` type-name `;`?
  => emit-slot(name: field-name, type: type-name, init-keyword: field-name,
               required-init-keyword: true)
rule field-name = identifier
rule type-name = `<` identifier `>`
rule identifier = [A-Za-z_] [A-Za-z0-9_?-]*
end
```

It is selected with `// grammar-activate: records`; later
`// staged-loko: records` regions are recognized by the interpreted grammar,
which produces a parse tree with rule names and spans. The `emit-class` and
`emit-slot` actions convert captures from that parse tree into structural class
forms with typed slots.
`ast.rs` consumes those structural forms directly as compiler-generated
definitions with source spans from the staged region. Materialized Loko is still
stored on each staged region for dumps, reports, and debugging, but the semantic
pipeline no longer reparses it as the source of truth. Rust still implements
the safe `emit-class`/`emit-slot` action primitives and records-specific
validation, but it is no longer a duplicate records parser or a bespoke
record-to-form walker.

`CalculatorRegionGrammar` follows the same source-authored/interpreted grammar
path for recognition, while Rust still converts the interpreted expression tree
into structural function forms. Both grammars still live behind the same
explicit registry protocol; there is no user package/loading story for external
grammar files yet.

Each staged adapter also exposes a `GrammarExtensionDescriptor`. The descriptor
is the readable protocol record for the extension:

```text
adapter: records
grammar: records / RecordsRegionGrammar
activation directive: // grammar-activate: records
region start: // staged-loko: records
region end: // end-staged-loko
accepted region: `record name` blocks with typed fields
capabilities: emit-frontend-forms
emits: frontend-class
provenance: records-region, record-definition, record-field
```

Concrete parses add three more record families:

- extension activations, tying an activation directive to a source region;
- extension emissions, one per frontend form emitted by the adapter;
- extension provenance, one per charged staged grammar rule.

These records are deliberately still read-only. They make staged extensions
visible as protocol data without claiming that semantic actions, arbitrary user
grammar packages, or a macro system exist yet.

## Parse Reports

The grammar frontend runs the source-authored base-Loko grammar and returns a
`GrammarParseReport`.

That report contains:

- the parsed `SyntaxTree`;
- the resolved language environment;
- the resolved grammar stack;
- projected grammar, direct-rule, and effective-rule records;
- grammar activations over source regions;
- staged regions with frontend forms, materialized ordinary Loko debug text,
  and inert source-data parse results;
- staged grammar extension activations, emitted frontend forms, and charged
  provenance rules;
- parse provenance with individual rule applications and per-rule CST node
  counts;
- grammar diagnostic facts that attach syntax diagnostics to the active
  grammar, activation, effective rule, source span, diagnostic code, and
  structured expected fragment when present;
- syntax diagnostics from the grammar parser.

The normal pipeline now has one explicit structured-input join point:

```text
GrammarParseReport.syntax + staged frontend forms -> AST -> semantic IR -> lowered IR -> execution_tape
```

`ast.rs` lowers staged `FrontendForm::Function` and `FrontendForm::Class`
values into AST definitions. Staged function bodies lower from structural
`FrontendExpression` records into AST expressions instead of generated text.
`sem.rs`, `lower.rs`, and `tape.rs` do not perform grammar lookup and continue
to consume ordinary AST/semantic products.

## Workbench Use

Use `interloko_lab` to inspect the grammar projection:

```sh
cargo run -p interloko_lab -- dump corpus/pass/generics/two_class_dispatch.loko --stage mop
cargo run -p interloko_lab -- eop corpus/pass/generics/two_class_dispatch.loko
cargo run -p interloko_lab -- registry corpus/pass/generics/two_class_dispatch.loko
cargo run -p interloko_lab -- extensions tools/interloko_lab/fixtures/staged_records.loko
cargo run -p interloko_lab -- inspect corpus/pass/generics/two_class_dispatch.loko grammar-registry:session
cargo run -p interloko_lab -- invoke-affordance corpus/pass/generics/two_class_dispatch.loko grammar-registry:session show-grammar-registry
cargo run -p interloko_lab -- invoke-affordance tools/interloko_lab/fixtures/staged_records.loko grammar-extension:records show-grammar-extension
cargo run -p interloko_lab -- inspect tools/interloko_lab/fixtures/staged_records.loko language-environment:staged-loko
cargo run -p interloko_lab -- invoke-affordance tools/interloko_lab/fixtures/staged_records.loko language-environment:staged-loko show-grammars
cargo run -p interloko_lab -- inspect corpus/pass/generics/two_class_dispatch.loko grammar:base-loko
cargo run -p interloko_lab -- invoke-affordance corpus/pass/generics/two_class_dispatch.loko grammar:base-loko show-direct-rules
cargo run -p interloko_lab -- invoke-affordance corpus/pass/generics/two_class_dispatch.loko grammar:base-loko show-effective-rules
cargo run -p interloko_lab -- invoke-affordance corpus/pass/generics/two_class_dispatch.loko grammar:base-loko show-grammar-stack
cargo run -p interloko_lab -- invoke-affordance corpus/pass/generics/two_class_dispatch.loko grammar-rule:base-loko/function-definition show-grammar-rule
cargo run -p interloko_lab -- invoke-affordance corpus/pass/generics/two_class_dispatch.loko language-environment:base-loko show-parse-trace
```

Workbench and corpus files can select the derived fixture with a leading
header:

```text
// grammar: derived-host
```

The default is `// grammar: base-loko`. The header is workbench/corpus session
input, not Loko syntax.

Use the staged calculator adapter like this:

```text
// grammar-activate: calculator

// staged-loko: calculator
helper = 40
// end-staged-loko

// staged-loko: calculator
main = helper() + 2
// end-staged-loko
```

The staged regions emit structural `frontend-function` forms. AST lowering
consumes those function forms and their structural expression bodies directly.
Reports also show a materialized ordinary-Loko debug projection:

```text
define function helper()
  40
end

define function main()
  helper() + 2
end
```

Inspect it with:

```sh
cargo run -p interloko_lab -- run tools/interloko_lab/fixtures/staged_calculator.loko
cargo run -p interloko_lab -- invoke-affordance tools/interloko_lab/fixtures/staged_calculator.loko language-environment:staged-loko show-parse-trace
```

Use the staged records adapter like this:

```text
// grammar-activate: records

// staged-loko: records
record circle
  radius: <integer>
end
// end-staged-loko

define function main()
  let c = make(<circle>, radius: 10);
  radius(c)
end
```

The records region emits a structural `frontend-class` form that AST lowering
consumes directly. Reports also show a materialized ordinary class definition
as a debug projection:

```text
define class <circle> (<object>)
  slot radius :: <integer>, required-init-keyword: radius:;
end
```

Inspect it with:

```sh
cargo run -p interloko_lab -- run tools/interloko_lab/fixtures/staged_records.loko
cargo run -p interloko_lab -- invoke-affordance tools/interloko_lab/fixtures/staged_records.loko language-environment:staged-loko show-parse-trace
```

The artifact graph now separates the frontend facts:

```text
source -> environment-resolution -> grammar-stack -> grammar-parse -> parse
```

This makes grammar-stack identity explicit without making ordinary method-body
edits look like grammar edits.

`show-parse-trace` prints grammar diagnostic facts without rendering localized
diagnostic prose. Presentation tools remain responsible for turning diagnostic
codes and structured args into user-facing text.

`show-parser-shadow` is now a parser-summary surface kept for continuity with
the self-hosting work. The Rust recursive-descent oracle has been removed, so it
reports the source-authored base-Loko grammar parser product without an oracle
comparison.

Example output:

```text
parser shadow status=oracle-unavailable
primary:
  implementation source-authored-base-loko-grammar
  normalized-nodes 5
  top-level-nodes 4
  top-level-signature class-definition,generic-definition,method-definition,function-definition
```

If another oracle is introduced later, the report can again switch to
`equivalent` or `diverged` and list normalized-node, top-level-count,
top-level-signature, diagnostic, or rule-application differences.

For staged regions, `show-parse-trace` and EOP records show the adapter name,
parser driver, oracle/fallback status, activation directive span, source span,
frontend forms, debug materialized source, and inert source-data result. For
records and calculator, the metadata is explicit:

```text
driver=interpreted-grammar
oracle=none
```

The inert result repeats those facts as `driver: interpreted-grammar` and
`oracle: none`, then includes the `rule-node` parse tree. The directive and
`// staged-loko:` markers are frontend/workbench metadata; they are not part of
the Loko language semantics.

## Source Data

`interloko_compiler::source_data` provides a small inert data model:

```text
symbol
string
integer
boolean
list
tagged record
```

The grammar MOP uses this for rule expression records, for example:

```text
grammar-rule(name: function-definition, expression: sequence(...), text: "...", location: "syntax.rs:Parser::parse_function")
```

Direct grammar rules also carry a typed `RuleExpression`. `show-expression`
renders both the readable expression and the inert `SourceData` form so tools
do not have to parse display text to understand the grammar projection.

This is deliberately not Loko syntax. It is a structural carrier for frontend
facts so later staged parsing or semantic actions can exchange data-like forms
without running host code or pretending macros already exist.

Frontend forms currently project to source data such as:

```text
frontend-function(name: main, ...)
frontend-binary(op: +, ...)
frontend-call(callee: helper, ...)
frontend-class(name: <circle>, superclass: <object>, ...)
frontend-slot(name: radius, type: <integer>, ...)
```

These records are the inspectable expander boundary. They are not executable
semantic actions, and they feed the normal grammar parser, AST, semantic IR, and
lowering pipeline.

## Deferred Design

Later slices may add:

- user-authored grammar declarations loaded from ordinary source files;
- structural semantic actions that emit forms or grammar deltas;
- wider base-Loko shadow grammar coverage beyond the current top-level subset;
- a complete structural frontend expression model for the full Loko expression
  language;
- macro hygiene and name-introduction rules;
- exact original-source span mapping for emitted forms;
- a public registry/capability policy for choosing staged grammar adapters;

Those later actions must remain deterministic and inspectable. They should emit
structural results, not run arbitrary host code.
