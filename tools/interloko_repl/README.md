# interloko_repl

`interloko_repl` is a small REPL over the existing Interloko compiler session pipeline.
Interactive terminal sessions use `reedline` for line editing, local in-memory
history, Ctrl-C/Ctrl-D handling, and completions. Piped input keeps the plain
stdio transcript mode used by tests and scripts.

The REPL keeps an in-memory source buffer of accepted definitions. Aggregate
source is rendered from those entries for compilation, `:source`, and expression
evaluation with one generated zero-argument scratch function.

Run it with:

```sh
cargo run -p interloko_repl
```

Definitions are entered as multiline `define ... end` or `define ... end;`
forms:

```loko
define function square(x)
  x * x
end;
```

Expression input is evaluated through the normal source -> syntax -> AST ->
semantic IR -> lowered IR -> tape pipeline:

```text
square(5)
```

Integer results print directly. The REPL and `interloko_lab` share the
[diagnostic settings](../../docs/diagnostics.md#choosing-a-catalog-and-locale) for catalog
selection, translation language and number formatting.

Interactive controls:

- Up/Down browse the local history for this process.
- Tab completes colon commands, `:dump` stages, dispatch IDs, and object IDs
  from the most recent artifacts.
- Input is highlighted in the editor: commands, Interloko keywords, class names,
  literals, comments, punctuation, and unknown tokens get distinct styles.
- Ctrl-C cancels the current line, and clears a pending multiline definition.
- Ctrl-D exits.
- ANSI color is used only for interactive TTY output.

Commands:

```text
:help
:quit
:source
:forms
:run <zero-arg-function>
:load <file>
:write <file>
:reload
:reset
:clear
:cancel
:clear-pending
:pending
:dump [syntax|ast|sem|mop|eop|lowered|tape|all]
:mop
:eop
:artifacts
:dispatch [dispatch-site-id]
:explain <object-id|name>
:inspect <object-id|name>
:affordances <object-id|name>
:show-form <form-id>
:drop-form <form-id>
:invoke <object-id> <affordance>
```

`:source` prints the rendered accepted source with line numbers. `:forms` lists
the top-level forms that have been accepted into the source buffer, including
whether each form was typed or loaded from a file. Each listed `form:fN` is an
inspectable REPL source-form object. `:inspect form:f0` describes the accepted
form, `:affordances form:f0` lists editor actions, and `:show-form form:f0` is
the direct spelling for `:invoke form:f0 show-source`. `:drop-form form:f0` is
the direct spelling for `:invoke form:f0 drop`; it compiles the candidate source
first, so diagnostics leave the previous buffer unchanged. Dropping a form
renumbers later forms; `:forms` always shows the current IDs.

`:explain <object-id|name>` is the shortest discovery path for a demo or a
fresh session. It resolves the same object names as `:inspect`, then prints a
compact summary, source span, defining source form when available, exposed
affordances, and useful next commands. Use it when you know the thing you care
about but do not yet know which object id or affordance to pull on next.

`:invoke <object-id> <affordance>` also runs supported compiler/session
environment-object affordances, including `inspect`, stage dumps, linked
slot/accessor views, dispatch views, dependency/artifact views, grammar views,
and `run` for zero-argument function objects. Mutating environment affordances
such as `add-method` and `edit-body` are still left to `interloko_lab` for now.

`:load <file>` replaces the source buffer with a Loko source file after
compiling it through the normal session pipeline; diagnostics leave the previous
buffer unchanged. `:write <file>` writes the same rendered source that `:source`
displays without line numbering; it does not change which file `:reload` uses.
`:reload` reloads the last loaded file and discards later typed definitions with
an explicit message. `:reset` clears accepted definitions and cached artifacts;
`:clear` is kept as an alias. `:pending` shows an unfinished multiline
definition. `:cancel` and `:clear-pending` discard it without changing accepted
source.

Current limits:

- no top-level mutation;
- no modules, macros, persistent image, or persistent history;
- expression evaluation currently prints integer results and reports
  non-integer runtime results as runtime errors;
- source-buffer form splitting uses compiler-reported top-level form spans, but
  editing individual loaded forms is still deferred;
- host-backed declarations are not parsed from REPL comments yet; use
  `interloko_lab` for file-based host registry examples.

The REPL is also a natural future integration point for Portolan-style
affordances and intents. This crate currently exposes Interloko EOP/MOP objects and
their affordance names directly; a Portolan bridge should consume those records
from the compiler/session layer rather than making the REPL own the action
model.
