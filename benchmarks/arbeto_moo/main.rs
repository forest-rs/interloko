//! Isolated comparison against a local mooR checkout. See run.sh.
#[path = "../../examples/arbeto_moo/src/ast.rs"]
mod ast;
mod fixture;
mod measure;

mod verb {
    include!(concat!(env!("OUT_DIR"), "/verb.rs"));
}

use arbeto::{Grammar, Parser};
use measure::measure_batch;
use moor_compiler::{CompileOptions, parse_program_frontend, parse_to_cst};
use std::hint::black_box;

fn measure(name: &str, corpus: &[&str], parse: impl Fn(&str)) {
    measure_batch(name, || {
        for source in corpus {
            parse(black_box(source));
        }
    });
}

// Both modes pay for initial growth and destruction on every measured pass.
// Only the lifetime of the parser changes.
fn compare_storage(
    name: &str,
    grammar: &Grammar<'static>,
    corpus: &[&str],
    parse: impl Fn(&mut Parser<'_, 'static>, &str),
) {
    measure(name, corpus, |s| parse(&mut grammar.parser(), s));
    measure_batch(&format!("{name} (reused)"), || {
        let mut parser = grammar.parser();
        for source in corpus {
            parse(&mut parser, black_box(source));
        }
    });
}

// Rowan stores syntax kinds and text. Project the rule names onto dense
// kinds once, outside the timed region. No actions or captures are needed
// by this syntax-only client.
fn green(parser: &mut Parser<'_, 'static>, rules: &[&str], source: &str) -> rowan::GreenNode {
    use arbeto::{SyntaxEvent, SyntaxKind};
    use rowan::{GreenNodeBuilder, SyntaxKind as RowanKind};
    let named = |name| RowanKind(1 + u16::try_from(rules.binary_search(&name).unwrap()).unwrap());
    let mut b = GreenNodeBuilder::new();
    parser
        .visit("verb", source, 0, |event| match event {
            SyntaxEvent::Start(e) => b.start_node(e.kind.name().map_or(RowanKind(0), named)),
            SyntaxEvent::Token(e) => {
                let kind = match e.kind {
                    SyntaxKind::Token { name, .. } => named(name),
                    SyntaxKind::Trivia { .. } => RowanKind(u16::MAX),
                    SyntaxKind::Literal { .. } => RowanKind(u16::MAX - 1),
                    SyntaxKind::CharacterClass { .. } => RowanKind(u16::MAX - 2),
                    _ => RowanKind(u16::MAX - 3),
                };
                b.token(kind, e.text);
            }
            SyntaxEvent::Finish => b.finish_node(),
        })
        .unwrap();
    b.finish()
}

#[derive(Default)]
struct TreeStats {
    nodes: usize,
    tokens: usize,
    max_depth: usize,
}

impl TreeStats {
    fn visit(&mut self, tree: &rowan::GreenNodeData, depth: usize) {
        self.nodes += 1;
        self.max_depth = self.max_depth.max(depth);
        for child in tree.children() {
            match child {
                rowan::NodeOrToken::Node(node) => self.visit(node, depth + 1),
                rowan::NodeOrToken::Token(_) => self.tokens += 1,
            }
        }
    }

    fn report(&self, parser: &str) {
        println!(
            "{parser} tree: {} nodes, {} tokens, max depth {}",
            self.nodes, self.tokens, self.max_depth
        );
    }
}

fn main() {
    let file = std::fs::read_to_string(std::env::args_os().nth(1).unwrap()).unwrap();
    let grammar = fixture::grammar();
    let mut rules: Vec<_> = grammar.rules().map(|r| r.name).collect();
    rules.sort_unstable();
    let mut arbeto_stats = TreeStats::default();
    let mut moor_stats = TreeStats::default();
    let mut corpus = Vec::new();
    let mut lowered = Vec::new();
    let mut parser = grammar.parser();
    let mut generated = verb::Parser::default();
    for (address, source) in fixture::verbs(&file) {
        let tree = parser.parse("verb", source, 0).unwrap();
        let syntax = parser.inspect("verb", source, 19);
        assert!(syntax.errors.is_empty(), "{address}");
        let region = syntax.root_at(0).unwrap();
        assert_eq!(
            region.leaves().map(|n| n.text()).collect::<String>(),
            source
        );
        assert_eq!(region, tree.root());
        let direct = generated.parse(source, 19).unwrap();
        assert_eq!(direct.root(), syntax.root(), "{address}");
        let ast = ast::Ast::lower(region.find_rule("verb").unwrap()).unwrap();
        assert_eq!(ast.ids().last(), Some(ast.root()));
        let ours = green(&mut parser, &rules, source);
        assert_eq!(
            ours,
            green(&mut grammar.parser(), &rules, source),
            "{address}"
        );
        assert_eq!(ours.to_string(), source);
        let (green, errors) = parse_to_cst(source);
        if !errors.is_empty() {
            eprintln!("mooR syntax rejected {address}");
            continue;
        }
        assert_eq!(green.to_string(), source);
        arbeto_stats.visit(&ours, 1);
        moor_stats.visit(&green, 1);
        corpus.push(source);
        if parse_program_frontend(source, CompileOptions::default()).is_ok() {
            lowered.push(source);
        }
    }
    drop(parser);
    println!(
        "{} shared lossless inputs ({} bytes), {} shared lowered inputs",
        corpus.len(),
        corpus.iter().map(|s| s.len()).sum::<usize>(),
        lowered.len()
    );
    moor_stats.report("mooR");
    arbeto_stats.report("Arbeto");
    measure("mooR Rowan", &corpus, |s| {
        black_box(parse_to_cst(s));
    });
    compare_storage("Arbeto syntax", &grammar, &corpus, |parser, s| {
        black_box(parser.inspect("verb", s, 0));
    });
    measure_batch("Arbeto generated syntax (reused)", || {
        let mut parser = verb::Parser::default();
        for &source in &corpus {
            black_box(parser.parse(black_box(source), 0).unwrap());
        }
    });
    compare_storage("Arbeto events", &grammar, &corpus, |parser, s| {
        parser
            .visit("verb", s, 0, |event| {
                black_box(event);
            })
            .unwrap();
    });
    compare_storage("Arbeto Rowan", &grammar, &corpus, |parser, s| {
        black_box(green(parser, &rules, s));
    });
    measure("mooR frontend", &lowered, |s| {
        black_box(parse_program_frontend(s, CompileOptions::default()).unwrap());
    });
    compare_storage("Arbeto indexed AST", &grammar, &lowered, |parser, s| {
        let tree = parser.parse("verb", s, 0).unwrap();
        let ast = ast::Ast::lower(tree.root().find_rule("verb").unwrap()).unwrap();
        black_box((tree, ast));
    });
    measure_batch("Arbeto generated indexed AST (reused)", || {
        let mut parser = verb::Parser::default();
        for &source in &lowered {
            let tree = parser.parse(black_box(source), 0).unwrap();
            let ast = ast::Ast::lower(tree.root().find_rule("verb").unwrap()).unwrap();
            black_box((tree, ast));
        }
    });
}
