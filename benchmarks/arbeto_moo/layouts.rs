//! Compare the same layout alternatives with and without suffix information.

mod fixture;
mod measure;

#[path = "../../examples/arbeto_moo/src/format.rs"]
mod format;
#[path = "../../examples/arbeto_moo/src/layout.rs"]
mod layout;
#[path = "../../examples/arbeto_moo/src/rules.rs"]
mod rules;

use layout::{DEFAULT_BUDGET, Strategy};
use measure::measure_batch;
use rules::Rules;
use std::hint::black_box;

fn invalid_verb(_: &arbeto::Grammar<'_>, _: &str, offset: usize) -> String {
    format!("invalid verb at byte {offset}")
}

fn main() {
    let file = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let inputs = fixture::verbs(&file);
    let grammar = fixture::grammar();
    let rules = format::rules(&grammar).unwrap();
    let mut parser = grammar.parser();
    let trees: Vec<_> = inputs
        .iter()
        .map(|(_, text)| parser.parse("verb", text, 0).unwrap())
        .collect();
    let build = || trees.iter().map(|t| format::document(&rules, t.root()));
    measure_batch("build documents", || {
        for doc in build() {
            black_box(doc);
        }
    });
    let documents: Vec<_> = build().collect();
    for width in [40, 80] {
        for strategy in [Strategy::Local, Strategy::Optimal] {
            let render = || {
                documents
                    .iter()
                    .map(|(docs, root)| docs.resolve(*root, width, strategy, DEFAULT_BUDGET))
            };
            let label = format!("{strategy:?} width {width}");
            measure_batch(&label, || {
                for report in render() {
                    black_box(report);
                }
            });
            let (mut work, mut hits, mut peak, mut fallbacks, mut excess) = (0, 0, 0, 0, 0);
            for (result, (_, input)) in render().zip(&inputs) {
                work += result.work;
                peak = peak.max(result.peak);
                hits += result.hits;
                fallbacks += usize::from(result.text.is_none());
                let output = result.text.as_deref().unwrap_or(input);
                excess += output
                    .lines()
                    .map(|l| l.chars().count().saturating_sub(width))
                    .sum::<usize>();
                if strategy == Strategy::Optimal {
                    assert_eq!(
                        output,
                        format::format(&grammar, &rules, input, width).unwrap()
                    );
                }
            }
            println!(
                "{label}: {work} work, {hits} cache hits, peak {peak} candidates, {fallbacks} fallbacks, {excess} excess columns"
            );
        }
    }
}
