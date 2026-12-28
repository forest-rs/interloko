# Arbeto railroad diagrams

Draw one rule as SVG with `arbeto_railroad::svg` or a whole grammar as
linked HTML with `arbeto_railroad::html`. Follow a blue rule to its
definition, use **Used by** to find its callers, or open **Expression**
to see the effective grammar expression.

Read from the open circle to the filled circle. A bypass above the track
makes a group optional. A return below it lets the group repeat. Choices
keep their grammar order from top to bottom. Purple dashed boxes test
input without consuming it. Captions show bindings, branch labels, cuts
and nesting. Orange literals use `␣` for spaces.

The tracks show the input expression. They leave automatic trivia skipping
implicit and keep actions in the expandable expression. Parameterized
calls and lookahead are compact labels. Recursion stays a rule reference.
