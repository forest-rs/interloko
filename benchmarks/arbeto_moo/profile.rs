//! Profile just the production lossless parser on the comparison inputs.
mod fixture;

use arbeto::interpret_region_lossless;
use std::hint::black_box;

#[cfg(feature = "dhat")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() {
    let file = std::fs::read_to_string(std::env::args_os().nth(1).unwrap()).unwrap();
    let grammar = fixture::grammar();
    let verbs = fixture::verbs(&file);
    let run = || {
        for &(_, src) in &verbs {
            black_box(interpret_region_lossless(&grammar, "verb", black_box(src), 0).unwrap());
        }
    };
    #[cfg(feature = "dhat")]
    {
        let _profiler = dhat::Profiler::builder()
            .file_name(std::env::args_os().nth(2).unwrap())
            .build();
        run();
    }
    #[cfg(not(feature = "dhat"))]
    {
        let start = std::time::Instant::now();
        while start.elapsed().as_secs() < 10 {
            run();
        }
    }
}
