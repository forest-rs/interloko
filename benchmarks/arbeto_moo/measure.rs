#[cfg(feature = "stats_alloc")]
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

// Allow callers to retain the output until after the timer stops. This
// separates opening a document from dropping every record in it.
pub fn measure_batch<T>(name: &str, mut run: impl FnMut() -> T) {
    run();
    #[cfg(feature = "stats_alloc")]
    {
        let region = stats_alloc::Region::new(ALLOC);
        let _output = run();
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
            let _output = run();
            *ms = start.elapsed().as_secs_f64() * 1000.;
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "{name}: {:.2} ms median ({:.2}..{:.2})",
            samples[3], samples[0], samples[6]
        );
    }
}
