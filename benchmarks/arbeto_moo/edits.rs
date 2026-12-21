//! Compare a whole-document rebuild and a single changed verb, then undo.

mod fixture;
mod measure;

use arbeto::{Document, Grammar, Span};
use measure::measure_batch;
use std::hint::black_box;

struct Snapshot {
    file: String,
    spans: Vec<Span>,
}

impl Snapshot {
    fn new(verbs: &[(&str, &str)], edit: Option<usize>) -> Self {
        let mut file = String::new();
        let mut spans = Vec::new();
        for (index, &(address, body)) in verbs.iter().enumerate() {
            file.push_str(address);
            file.push('\n');
            let start = file.len();
            if edit == Some(index) {
                file.push_str("/* π */ return foo();\n");
            }
            file.push_str(body);
            spans.push(Span::new(start, file.len()));
            file.push_str(".\n");
        }
        Self { file, spans }
    }

    fn check(&self, grammar: &Grammar<'static>, document: &Document<'_, 'static>) {
        let mut parser = grammar.parser();
        assert_eq!(document.regions().len(), self.spans.len());
        for (region, span) in document.regions().iter().zip(&self.spans) {
            let fresh = parser.inspect("verb", &self.file[span.start..span.end], span.start);
            assert!(fresh.errors.is_empty());
            assert_eq!(region.root(), fresh.root());
            assert_eq!(region.errors, fresh.errors);
            assert_eq!(region.metrics, fresh.metrics);
        }
    }
}

fn main() {
    let file = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let verbs = fixture::verbs(&file);
    let middle = verbs.len() / 2;
    let original = Snapshot::new(&verbs, None);
    let edited = Snapshot::new(&verbs, Some(middle));
    let grammar = fixture::grammar();
    let mut doc = Document::new(grammar.parser(), "verb");
    doc.update(0, &original.file, &original.spans).unwrap();
    for next in [&edited, &original] {
        let change = doc.update(doc.revision(), &next.file, &next.spans).unwrap();
        assert_eq!(change.parsed, middle..middle + 1);
        next.check(&grammar, &doc);
        println!("{change:?}");
    }

    measure_batch("rebuild pair", || {
        for next in [&edited, &original] {
            let mut fresh = Document::new(grammar.parser(), "verb");
            fresh.update(0, &next.file, &next.spans).unwrap();
            black_box(fresh);
        }
    });
    measure_batch("unchanged pair", || {
        for _ in 0..2 {
            black_box(
                doc.update(doc.revision(), &original.file, &original.spans)
                    .unwrap(),
            );
        }
    });
    measure_batch("edit and undo", || {
        for next in [&edited, &original] {
            black_box(doc.update(doc.revision(), &next.file, &next.spans).unwrap());
        }
    });
    let mut parser = grammar.parser();
    measure_batch("isolated verb pair", || {
        for next in [&edited, &original] {
            let span = next.spans[middle];
            let text = &next.file[span.start..span.end];
            black_box(parser.inspect("verb", text, span.start).into_tree());
        }
    });
}
