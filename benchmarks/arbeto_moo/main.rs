//! Isolated comparison against a local mooR checkout. See run.sh.
#[path = "../../examples/arbeto_moo/src/ast.rs"]
mod ast;

use arbeto::{CompiledGrammar, interpret_region_lossless, parse_grammar_source_full};
use moor_compiler::{CompileOptions, parse_program_frontend, parse_to_cst};
use std::hint::black_box;

#[cfg(feature = "stats_alloc")]
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

fn measure(name: &str, corpus: &[&str], parse: impl Fn(&str)) {
    let run = || {
        for source in corpus {
            parse(black_box(source));
        }
    };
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

fn main() {
    let file = std::fs::read_to_string(std::env::args_os().nth(1).unwrap()).unwrap();
    // Only the pinned LambdaCore-17May04 snapshot. Exclude all record framing.
    let mut rest = &file[1_224_411..];
    assert!(rest.starts_with("#0:0\n"));
    let grammar = CompiledGrammar::compose(
        parse_grammar_source_full(include_str!("../../examples/arbeto_moo/verb.grammar")),
        [],
    )
    .unwrap();
    let mut corpus = Vec::new();
    let mut lowered = Vec::new();
    for _ in 0..1727 {
        let (address, body) = rest.split_once('\n').unwrap();
        let end = if body.starts_with(".\n") {
            0
        } else {
            body.find("\n.\n").unwrap() + 1
        };
        let source = &body[..end];
        rest = &body[end + 2..];
        let tree = interpret_region_lossless(&grammar, "verb", source, 0)
            .unwrap()
            .root;
        assert_eq!(tree.leaves().map(|n| n.text).collect::<String>(), source);
        let ast = ast::Ast::lower(tree.find_rule("verb").unwrap()).unwrap();
        assert_eq!(ast.ids().last(), Some(ast.root()));
        let (green, errors) = parse_to_cst(source);
        if !errors.is_empty() {
            eprintln!("mooR syntax rejected {address}");
            continue;
        }
        assert_eq!(green.to_string(), source);
        corpus.push(source);
        if parse_program_frontend(source, CompileOptions::default()).is_ok() {
            lowered.push(source);
        }
    }
    assert!(rest.starts_with("0 clocks\n"));
    println!(
        "{} shared lossless inputs ({} bytes), {} shared lowered inputs",
        corpus.len(),
        corpus.iter().map(|s| s.len()).sum::<usize>(),
        lowered.len()
    );
    measure("mooR Rowan", &corpus, |s| {
        black_box(parse_to_cst(s));
    });
    measure("Arbeto RuleNode", &corpus, |s| {
        black_box(interpret_region_lossless(&grammar, "verb", s, 0).unwrap());
    });
    measure("mooR frontend", &lowered, |s| {
        black_box(parse_program_frontend(s, CompileOptions::default()).unwrap());
    });
    measure("Arbeto indexed", &lowered, |s| {
        let tree = interpret_region_lossless(&grammar, "verb", s, 0)
            .unwrap()
            .root;
        let ast = ast::Ast::lower(tree.find_rule("verb").unwrap()).unwrap();
        black_box((tree, ast));
    });
}
