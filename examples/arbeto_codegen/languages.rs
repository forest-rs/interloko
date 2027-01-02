//! Grammars shared by the build script and interpreter comparisons.
use arbeto::{Grammar, parse_grammar_source};

#[path = "../../crates/interloko_compiler/src/grammar_frontend/source_rules.rs"]
mod source_rules;

pub fn interloko() -> Grammar<'static> {
    Grammar::from_source(source_rules::parse_source_rules(include_str!(
        "../../crates/interloko_compiler/grammars/base_loko.arbeto"
    )))
    .unwrap()
}

pub fn smalltalk() -> Grammar<'static> {
    Grammar::compile(include_str!("../arbeto_languages/smalltalk.arbeto")).unwrap()
}

// Exercise nullable roots and speculative callbacks in the prefix tests.
pub fn probe() -> Grammar<'static> {
    Grammar::compile(
        "
        rule record = symbol | `(` nested:record `)` | (&word !reserved word `;`)?
        rule trivia raw = [\\s]+ | comment
        rule comment = `{` until(`end`) `end`
        rule symbol raw = [λ]
        rule word token = [a-z]+
        rule reserved = `end`
    ",
    )
    .unwrap()
}

pub fn prefixes() -> Grammar<'static> {
    Grammar::compile(
        "
        rule root raw = `(` root? `)` | field | `:` spaced
        rule field raw = prefix? tag* i`rel` (`.` name)?
        rule prefix raw = `custom` [ ]+
        rule tag raw = `@` name
        rule name raw = [a-z]+
        rule spaced = `x` (`.` name)?
        rule trivia raw = [ ]+
        ",
    )
    .unwrap()
}

pub fn lexical() -> Grammar<'static> {
    Grammar::compile(
        "
        rule file = `(` price pair<letter> path `)`
        rule price lexical token = [0-9]+ `.` [0-9]+
        rule pair<x> lexical = x `-` x
        rule path lexical = path `/` letter | letter
        rule letter raw = [a-z]
        rule trivia raw = [_]+
        ",
    )
    .unwrap()
}

pub fn shapes() -> Grammar<'static> {
    let mut source = parse_grammar_source(
        "
        rule root inline = value:item
        rule item inline = `(` item `)` | leaf
        rule leaf inline = keyword | word | marked | action | digits | hex
        rule digits token = digit+
        rule digit raw = [0-9]
        rule keyword token = k`new`
        rule word-char raw = [a-z]
        rule hex raw token = `#x` [0-9a-fA-F]+
        rule word token = [a-z]+
        rule marked inline = [!] #bang | [?]
        rule action inline = [+] => add()
    ",
    );
    for rule in &mut source.rules {
        match rule.name {
            "digit" => rule.excluded_text.push("0"),
            "word" => rule.excluded_text.push("for"),
            "item" => rule.excluded_text.push("(blocked)"),
            _ => {}
        }
    }
    Grammar::from_source(source).unwrap()
}

pub fn moo() -> Grammar<'static> {
    Grammar::compose(
        parse_grammar_source(include_str!("../arbeto_moo/numbers.arbeto")),
        [parse_grammar_source(include_str!(
            "../arbeto_moo/verb.arbeto"
        ))],
    )
    .unwrap()
}

pub fn forwarded() -> Grammar<'static> {
    Grammar::compile(
        "
        rule root = wrap<word> | wrap<`+`> | wrap<[0-9]>
        rule wrap<x> = x | `(` wrap<x> `)`
        rule word token = [a-z]+
        ",
    )
    .unwrap()
}

pub fn captures() -> Grammar<'static> {
    Grammar::compose(
        parse_grammar_source(
            "
            grammar base
            rule pair = parts:helper head:word more:word rest
            rule expr = left:word right:word #pair
            rule helper local inline = `a` `b`
            rule rest inline = more:word rest?
            rule word token = [0-9]
            end
        ",
        ),
        [parse_grammar_source(
            "
            grammar dialect extends base
            rule helper := `c`
            rule expr := left:letter right:letter #pair
            rule letter token = [a-z]
            rule file = super.expr expr
            end
        ",
        )],
    )
    .unwrap()
}

pub fn blocks() -> Grammar<'static> {
    Grammar::compile(
        "
        rule file = item:^block items:(block?)*
        rule block = node:[a-z]
    ",
    )
    .unwrap()
}

pub fn lists() -> Grammar<'static> {
    Grammar::compile(
        "
        rule list = `(` `)` #empty
            | `(` first:item rest:item* tail:dotted-tail? `)` #cons
        rule dotted-tail = `.` cdr:item
        rule item = list | symbol
        rule symbol token = [a-z]+
        rule trivia = [\\s]+ #space | comment #block
        rule comment = `#|` (comment | !`|#` ([\\n] | [^\\n]))* `|#`
    ",
    )
    .unwrap()
}

pub fn arithmetic() -> Grammar<'static> {
    let base = parse_grammar_source(
        "
        grammar arithmetic
        rule expr = lhs:sum `=` rhs:sum #equal | sum #plain
        rule sum = lhs:sum `+` rhs:term #add
            | `-` term #negate | term #term
        rule term = lhs:term `*` rhs:atom #multiply | atom #atom
        rule atom = `(` expr `)` | number
        rule number token = [0-9]+
        ",
    );
    let subtraction = parse_grammar_source(
        "
        grammar subtraction extends arithmetic
        rule sum += lhs:sum `-` rhs:term #subtract
        ",
    );
    Grammar::compose(base, [subtraction]).unwrap()
}

pub fn assignment() -> Grammar<'static> {
    Grammar::compile(
        "
        rule expr = lhs:atom `:=` rhs:expr #assign | sum #value
        rule sum = sum ^`+` term | `-` term | term
        rule term = term ^`*` atom | atom
        rule atom = nest(`(`, expr, `)`) | [0-9]
        ",
    )
    .unwrap()
}

pub fn ordered() -> Grammar<'static> {
    Grammar::compile(
        "
        rule root = root `!` #bang | `a` #first | root `?` #question
            | root empty #stalled | `b` #second | word #word
        rule word raw token = word [y] | [x]
        rule empty = [c]?
        ",
    )
    .unwrap()
}

pub fn cuts() -> Grammar<'static> {
    Grammar::compile(
        "
        // Each prefix selects one context for the same committed match.
        rule root = `d` direct | `r` recursive
            | `t` pair<[a]>
            | `u` forward<^`a`>
            | `v` (forward<^[a]> | [a])
            | `w` choose<^recursive>
            | `o` (direct | `a`)
            | `p` direct? `a`
            | `s` direct* `a`
            | `n` !direct `a`
            | `e` expr
            | `f` (expr | number `-`)

        // Only the second use of x commits the first branch of choose.
        rule pair<x> = choose<x> `:` choose<^x>
        rule forward<x> = choose<x>
        rule choose<x> = held:x `!` | [a] | x

        rule direct = held:(^`a` `!`) | `a` | `b`
            | ^`:` word `!` | `:` word
            | (`x` | ^`y` `!`) | `y`
            | (^`c` `!` | `c`) `?` | `c`
        rule word token = [a-z]+
        rule recursive = ^`(` recursive `)` | `(` `a` `)`
            | held:(^`a` `!`) | `a`
            | (`x` | ^`y` `!`) | `y`

        // The cut must rule out #missing as well as a shorter prefix.
        rule expr = lhs:expr op:^`-` rhs:number #subtract
            | expr `-` #missing
            | ^`!` number #prefix | `!` #bare | number #atom
        rule number token = [0-9]+
        ",
    )
    .unwrap()
}

pub fn editor() -> Grammar<'static> {
    Grammar::compile(
        r"
        rule file = items:declaration*
        rule editing = (declaration | name | number | `=` | [\s\S])*
        rule declaration = key:name `=` number `;` #assignment
        rule name lexical token = [a-z]+
        rule number lexical token = [0-9]+
        rule trivia raw = space | comment
        rule space raw = [\s]+
        rule comment raw = `//` [^\n]*
    ",
    )
    .unwrap()
}

pub const SCOPES: &str = "
    trivia#comment @comment
    declaration >> trivia#comment @comment.doc
    name @variable
    number @number
    declaration#assignment:key @property
    file > declaration#assignment:key if `self` | `super` @builtin
    file >> number if [0][0-9]+ @number.padded
    `=` @operator
";

pub fn basic() -> Grammar<'static> {
    Grammar::compile(
        "
        rule line = print (number | name)
        rule print lexical token = k`PRINT` | k`print`
        rule word-char raw = [A-Za-z]
        rule number lexical token = [0-9]+
        rule name lexical token = [A-Za-z]+
    ",
    )
    .unwrap()
}
