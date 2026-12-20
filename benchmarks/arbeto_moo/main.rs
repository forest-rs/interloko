//! Isolated comparison against a local mooR checkout. See run.sh.
#[path = "../../examples/arbeto_moo/src/ast.rs"]
mod ast;
mod fixture;

use arbeto::{CompiledGrammar, Parser, RuleNodeKind};
use moor_compiler::{CompileOptions, parse_program_frontend, parse_to_cst};
use std::hint::black_box;

#[cfg(feature = "stats_alloc")]
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

fn measure(name: &str, corpus: &[&str], parse: impl Fn(&str)) {
    measure_batch(name, || {
        for source in corpus {
            parse(black_box(source));
        }
    });
}

fn measure_batch(name: &str, run: impl Fn()) {
    run();
    #[cfg(feature = "stats_alloc")]
    {
        let region = stats_alloc::Region::new(ALLOC);
        run();
        let delta = region.change();
        println!(
            "{name}: {} alloc, {} realloc, {} bytes",
            delta.allocations, delta.reallocations, delta.bytes_allocated
        );
    }
    #[cfg(not(feature = "stats_alloc"))]
    {
        let mut samples = [0.; 7];
        for ms in &mut samples {
            let start = std::time::Instant::now();
            run();
            *ms = start.elapsed().as_secs_f64() * 1000.;
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "{name}: {:.2} ms median ({:.2}..{:.2})",
            samples[3], samples[0], samples[6]
        );
    }
}

// Both modes pay for initial growth and destruction on every measured pass.
// Only the lifetime of the parser changes.
fn compare_storage(
    name: &str,
    grammar: &CompiledGrammar<'static>,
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
    use arbeto::{RuleNodeKind, SyntaxEvent};
    use rowan::{GreenNodeBuilder, SyntaxKind};
    let named = |name| SyntaxKind(1 + u16::try_from(rules.binary_search(&name).unwrap()).unwrap());
    let mut b = GreenNodeBuilder::new();
    parser
        .visit_lossless("verb", source, 0, |event| match event {
            SyntaxEvent::Start(e) => b.start_node(e.kind.name().map_or(SyntaxKind(0), named)),
            SyntaxEvent::Token(e) => {
                let kind = match e.kind {
                    RuleNodeKind::Token { name, .. } => named(name),
                    RuleNodeKind::Trivia { .. } => SyntaxKind(u16::MAX),
                    RuleNodeKind::Literal { .. } => SyntaxKind(u16::MAX - 1),
                    RuleNodeKind::CharacterClass { .. } => SyntaxKind(u16::MAX - 2),
                    _ => SyntaxKind(u16::MAX - 3),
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

fn check_syntax(cursor: arbeto::SyntaxCursor<'_, '_, '_>, node: &arbeto::RuleNode<'_, '_>) {
    let element = cursor.element();
    assert_eq!(element.kind, node.kind);
    assert_eq!(element.span, node.span);
    assert_eq!(element.text, node.text);
    assert_eq!(element.binding_name, node.binding_name);
    assert_eq!(element.alternative_name, node.alternative_name);
    let mut children = cursor.children().filter(|c| !matches!(c.element().kind, RuleNodeKind::Trivia { .. }));
    for child in &node.children {
        check_syntax(children.next().unwrap(), child);
    }
    assert!(children.next().is_none());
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
    for (address, source) in fixture::verbs(&file) {
        let tree = parser.parse("verb", source, 0).into_result().unwrap().root;
        let syntax = parser.parse_syntax("verb", source, 19);
        assert!(syntax.errors.is_empty(), "{address}");
        let region = syntax.root_at(0).unwrap();
        assert_eq!(region.leaves().map(|n| n.text()).collect::<String>(), source);
        check_syntax(region.find_rule("verb").unwrap(), &tree);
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
    compare_storage("Arbeto plain", &grammar, &corpus, |parser, s| {
        black_box(parser.parse("verb", s, 0).into_result().unwrap());
    });
    compare_storage("Arbeto syntax", &grammar, &corpus, |parser, s| {
        black_box(parser.parse_syntax("verb", s, 0));
    });
    compare_storage("Arbeto events", &grammar, &corpus, |parser, s| {
        parser
            .visit_lossless("verb", s, 0, |event| {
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
        let tree = parser.parse_syntax("verb", s, 0).into_result().unwrap();
        let ast = ast::Ast::lower(tree.root().find_rule("verb").unwrap()).unwrap();
        black_box((tree, ast));
    });
}
