# Grammar composition

Use [`Grammar::compose`](crate::Grammar::compose) to combine independent layers in host order.
The base comes first. Later layers take priority. Each layer can omit `extends`
or name an earlier layer it requires. All layers share a rule namespace.
Give independent helpers distinct names. Two definitions of `helper` with
`=` conflict even if both mark it `local`. The modifier controls how
calls resolve within the shared namespace.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar base
        rule value = [0-9] #digit | `nil` #nil
    end
");

let flags = parse_grammar_source(r"
    grammar flags extends base
        rule value += `yes` #yes
    end
");

let strict = parse_grammar_source(r"
    grammar strict extends base
        // Remove the named alternative inherited from base.
        rule value -= nil
    end
");

let plain = Grammar::compose(&base, []).unwrap();
let grammar = Grammar::compose(&base, [&flags, &strict]).unwrap();
assert_eq!(grammar.header().extends, Some("base"));
assert_eq!(grammar.parent().unwrap().name(), Some("flags"));
assert!(plain.parser().parse("value", "nil", 0).is_ok());
let parsed = grammar.parser().parse("value", "yes", 0).unwrap();
assert_eq!(parsed.matched().unwrap().element().alternative_name, Some("yes"));
assert!(grammar.parser().parse("value", "nil", 0).is_err());
```

For inspection, use `header().extends` to read a layer's declared dependency.
`parent()` still returns the previous composition state used by `super`.
Compiled grammar equality includes the declared dependency.

Borrow sources to reuse them across dialects. The grammar borrows their
declarations for its lifetime and builds its own index and edited choices.
Passing sources by value still moves the declarations into the grammar.
Use the same form for the base and layers in `compose`. Each `push_layer`
accepts either form independently.

In `strict`, `super.value` sees both `base` and `flags`. Call
[`Grammar::resolve_target`](crate::Grammar::resolve_target) instead to follow only the declared
parent links.

## Explaining a choice

[`Grammar::explain_alternative`](crate::Grammar::explain_alternative) returns the changes to one label
in composition order. Each change points to the original declaration and
its source span. A removed label has a history and no active branch. A label
that never existed returns `None`. The query scans the authored edits for
that label and looks up the final branch only if the label survived.

```rust
use arbeto::{AlternativeChangeKind::*, Grammar, parse_grammar_source};

let turtle = parse_grammar_source(r"
    grammar Turtle
        rule command = `forward` #forward | `wait` #wait
    end
");

let color = parse_grammar_source(r"
    grammar Color extends Turtle
        rule command += `color` #color
    end
");

let print = parse_grammar_source(r"
    grammar Print extends Turtle
        rule command -= wait
    end
");

let mut grammar = Grammar::compose(&turtle, [&color]).unwrap();
grammar.push_layer(&print).unwrap();

let wait = grammar.explain_alternative("command", "wait").unwrap();
let changes = wait.changes.iter()
    .map(|change| (change.kind, change.owner_grammar))
    .collect::<Vec<_>>();
assert_eq!(changes, [(Defined, Some("Turtle")), (Removed, Some("Print"))]);
assert!(wait.active.is_none());

let color = grammar.explain_alternative("command", "color").unwrap();
assert_eq!(color.active.unwrap().owner_grammar, Some("Color"));
assert!(grammar.explain_alternative("command", "jump").is_none());

// Undo Print. Color stays in place and wait is available again.
assert!(grammar.pop_layer());
let wait = grammar.explain_alternative("command", "wait").unwrap();
assert_eq!(wait.active.unwrap().owner_grammar, Some("Turtle"));
assert_eq!(wait.changes.len(), 1);
```

A whole-rule replacement (`:=`) can remove labels or supply new bodies
for existing ones. Inspect [`AlternativeChange::rule`](crate::AlternativeChange::rule) to distinguish a
replacement from an explicit subtraction. Use [`Grammar::named_alternatives`](crate::Grammar::named_alternatives)
for the active labels in matching order.

## Changing the stack

Use [`Grammar::push_layer`](crate::Grammar::push_layer) to try a new dialect on an existing
grammar. It builds and checks one new effective rule table. A failed push
leaves the grammar unchanged. [`Grammar::pop_layer`](crate::Grammar::pop_layer) restores the
previous table without recompiling. At the base it returns `false`.

To change an earlier layer, pop back to the last unchanged layer and push
the revised sources in order. Borrow the parsed sources you want to reuse.
[`Grammar::compose`](crate::Grammar::compose) remains the one-call option for a fixed stack.

## Inheritance and effective rules

Grammars can extend another grammar with `grammar Child extends Parent`. Child
rules may introduce new rules (`=`), explicitly override an ancestor rule
(`:=`), prepend alternatives to an inherited choice (`+=`), or remove
alternatives by label (`-=`). Each branch keeps the scope of the grammar
that contributed it.

```text
grammar expressions
rule expr = expr `+` [0-9] #sum | expr `-` [0-9] #difference | [0-9] #digit
end

grammar digits extends expressions
rule expr -= sum | difference
end
```

The right side of `-=` lists labels without the `#`. Unlabeled alternatives
and the relative order of surviving branches are preserved. Strict compilation
rejects missing or repeated labels and edits that leave no alternatives.
Another layer can reuse a removed label. For a parameterized rule, repeat
its parameter list on the edit. Write `rule a- = b` with a space if
the rule name ends in a hyphen. The compact form `rule a-=b` subtracts
the label `b` from `a`.

Selectors never call rules. Without an inherited target, compilation
reports `unknown-super-rule`.

[`Grammar::resolve_stack`](crate::Grammar::resolve_stack) and [`Grammar::resolve_target`](crate::Grammar::resolve_target)
resolve a set of [`ParsedGrammarSource`](crate::ParsedGrammarSource) values by header name and `extends`
clauses, checking for missing parents, inheritance cycles, duplicate names,
invalid edit targets, unresolved references and argument counts.

## Dispatch

Ordinary rule references and parameterized calls use the composed grammar.
A name must still exist in the layer that references it or an ancestor.
A formal parameter shadows rule names and evaluates its argument in the
caller's scope.

```text
grammar base
rule program = expr+
rule expr = digit | `(` expr `)`
rule digit local = [0-9]
end

grammar dialect extends base
rule expr += `yes`
rule digit := [a-f]
end
```

Parsing `program` in the dialect accepts `(yes) 2`. Calls to `digit` in the
base grammar keep their original definition because the helper is `local`.
Calling `digit` directly in the dialect selects its new definition.

- Inherited calls see overrides by default. Mark a helper `local`
  to preserve lexical binding. In Rust, [`SourceAuthoredRule::local`](crate::SourceAuthoredRule::local)
  defaults to `false`.
- Use `=` for new rules and `:=` to replace an inherited rule. Strict
  compilation reports `implicit-override` for accidental replacements.
  Keep the parameter count of the inherited rule.
- `+=` builds a single ordered choice. Read the matched label on the
  rule itself, including for inherited alternatives. New and inherited
  branches share a cut boundary. Use `rule expr := extra | super.expr`
  when you want a separate parent node.
- After `+=` or `-=`, the effective rule's [`SourceAuthoredRule::action`](crate::SourceAuthoredRule::action) is
  `None`. Use `node.action(&grammar)` to get the winning action even on an
  unlabeled branch.
- `name*` follows the same binding precedence as `name`. Rename a
  colliding binding if you meant to collect every child of a rule.
  Hosts matching action terms directly should handle
  [`GrammarActionTerm::CaptureAllByName`](crate::GrammarActionTerm::CaptureAllByName). Give each action argument and
  record field a unique name. Duplicate names produce `invalid-action`.
- `super.name` selects the previous definition relative to the layer that
  wrote the reference. Calls inside that definition follow the same dispatch
  rules as any other body.

## Extending a left-recursive rule

Only recursive alternatives **before** the first successful base case
can grow it. Given ``expr = expr `+` digit | digit``, prepending `[x]` to
`expr` makes `x` match immediately and leaves `+1` unmatched in `x+1`.
To extend the operands, give them a separate rule.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source(r"
    grammar arithmetic
    rule expr = expr `+` atom #sum | atom
    rule atom = [0-9] #number
");

let variables = parse_grammar_source(r"
    grammar variables extends arithmetic
    // Add a new operand without changing the recursive choice.
    rule atom += [x] #variable
");

let grammar = Grammar::compose(base, [variables]).unwrap();
let parsed = grammar.parser().parse("expr", "x+1", 0).unwrap();
assert_eq!(parsed.matched().unwrap().element().alternative_name, Some("sum"));
```

A labeled group grows inside its own choice before the outer choice grows.
For ``expr = (expr `+` digit | digit) #sum`` extended with
``expr += expr `*` digit #product``, `1+2*3` matches. In `1*2+3` the product
has already grown, so the group cannot resume to consume `+3`.

## Following a rule through overrides

[`RuleId`](crate::RuleId) identifies a slot. [`DeclarationId`](crate::DeclarationId)
identifies one definition or edit in the stack. Adding a dialect preserves the
slots of inherited names, even when their implementations change.

```rust
use arbeto::{Grammar, parse_grammar_source};

let base = parse_grammar_source("
    grammar base
    rule digit = [0-9]
    end
");
let mut grammar = Grammar::compose(base, []).unwrap();
let digit = grammar.effective_rule("digit").unwrap();
let (slot, original) = (digit.id, digit.declaration_id);

grammar.push_layer(parse_grammar_source("
    grammar hex extends base
    rule digit := [0-9A-F]
    end
")).unwrap();

let hex = grammar.effective_rule_by_id(slot).unwrap();
assert_ne!(hex.declaration_id, original);
assert_eq!(grammar.declaration(original).unwrap().name, "digit");
```

IDs are local to a stack. Reacquire IDs for layers you pop and replace.
For an edited choice, `grammar.alternative_ids(slot)` returns each surviving
branch in matching order, including unlabeled branches. Each [`AlternativeId`](crate::AlternativeId)
points back to the declaration that contributed it. Its index counts from
zero in that declaration, so removing an earlier alternative leaves the ID
unchanged. Use `grammar.declaration(id.declaration)` to find the original
action and source span. Labeled branches expose the same ID through
[`NamedAlternative::id`](crate::NamedAlternative::id).

## Inspecting a compiled grammar

Inherited rules live in their original layer. [`Grammar::rules`](crate::Grammar::rules)
iterates over borrowed effective rules in base-first order. Use
[`Grammar::rule`](crate::Grammar::rule) for lookup by name. [`Grammar::direct_rules`](crate::Grammar::direct_rules)
returns the layer's original declarations as a borrowed slice.

[`Grammar::direct_rules`](crate::Grammar::direct_rules) and [`Grammar::effective_rules`](crate::Grammar::effective_rules)
expose read-only inspection of direct vs effective rules with owning-grammar
provenance ([`EffectiveRule`](crate::EffectiveRule), [`EffectiveRuleResolution`](crate::EffectiveRuleResolution), [`OverriddenRule`](crate::OverriddenRule)).

```rust
use arbeto::{
    Grammar, EffectiveRuleResolution,
    parse_grammar_source,
};

let base = parse_grammar_source(r"
    grammar base
        rule expr = number | ident
        rule number = [0-9]+
        rule ident = [a-z]+
    end
");

let extended = parse_grammar_source(r"
    grammar hex_ext extends base
        rule expr += hex
        rule hex raw = `0` [x] [0-9a-fA-F]+
    end
");

let compiled = Grammar::resolve_target(&[base, extended], "hex_ext")
    .expect("inheritance stack resolves cleanly");

assert!(compiled.parser().parse("expr", "0xFF", 0).is_ok());
assert!(compiled.parser().parse("expr", "42", 0).is_ok());

let expr = compiled.effective_rule("expr").expect("expr effective rule");
assert_eq!(expr.resolution, EffectiveRuleResolution::Override);
assert_eq!(expr.owner_grammar, Some("hex_ext"));
assert_eq!(
    expr.overridden.map(|rule| rule.owner_grammar),
    Some(Some("base"))
);

let number = compiled.effective_rule("number").expect("number effective rule");
assert_eq!(number.resolution, EffectiveRuleResolution::Inherited);
assert_eq!(number.owner_grammar, Some("base"));

let hex = compiled.effective_rule("hex").expect("hex effective rule");
assert_eq!(hex.resolution, EffectiveRuleResolution::Direct);
assert_eq!(hex.owner_grammar, Some("hex_ext"));
```
