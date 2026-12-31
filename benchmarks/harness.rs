//! Std-only benchmark helper shared by every `bench_*` example. See `benchmarks/README.md`.
//!
//! Include it from a harness with:
//!
//! ```ignore
//! #[path = "../../benchmarks/harness.rs"]
//! mod harness;
//! ```
//!
//! Results go to stdout as JSONL, progress goes to stderr.

#![allow(dead_code)]

use std::collections::HashSet;
use std::hint::black_box;
use std::time::{Duration, Instant};

/// Fast operations are batched until one sample takes at least this long, so that the
/// `Instant::now` overhead stays negligible.
const MIN_SAMPLE: Duration = Duration::from_micros(20);
const MIN_SAMPLES: usize = 20;
const MAX_SAMPLES: usize = 2000;

pub struct Suite {
    suite: &'static str,
    target: Duration,
    filter: Option<String>,
    seen: HashSet<String>,
}

impl Suite {
    /// Parses `--quick` and `--filter <substring>` from the command line.
    pub fn from_args(suite: &'static str) -> Self {
        let mut target = Duration::from_secs(1);
        let mut filter = None;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--quick" => target = Duration::from_millis(50),
                "--filter" => match args.next() {
                    Some(value) => filter = Some(value),
                    None => usage("--filter needs a value"),
                },
                other => usage(&format!("unknown argument `{other}`")),
            }
        }
        Suite {
            suite,
            target,
            filter,
            seen: HashSet::new(),
        }
    }

    /// Whether `--filter` selects `name`. Use it to skip expensive fixture setup.
    pub fn enabled(&self, name: &str) -> bool {
        self.filter.as_deref().is_none_or(|f| name.contains(f))
    }

    /// Times `routine`, batching it automatically when it is fast. Dropping the returned
    /// value is part of the measurement.
    pub fn bench<O>(&mut self, name: &str, notes: &str, mut routine: impl FnMut() -> O) {
        if !self.begin(name) {
            return;
        }
        let per_op = self.warm_up(|| {
            let start = Instant::now();
            black_box(routine());
            start.elapsed()
        });
        let batch = (MIN_SAMPLE.as_nanos() / per_op.as_nanos().max(1) + 1) as usize;
        let samples = self.sample_count(per_op * batch as u32);
        let mut times = Vec::with_capacity(samples);
        for _ in 0..samples {
            let start = Instant::now();
            for _ in 0..batch {
                black_box(routine());
            }
            times.push(start.elapsed().as_nanos() as f64 / batch as f64);
        }
        self.report(name, notes, samples * batch, times);
    }

    /// Times only `routine`; `setup` and `teardown` run untimed around every call and the
    /// routine's output is dropped by `teardown`. `ctx` is the state all three share (e.g. a
    /// database connection). Never batched, so avoid it for operations under about 1 us.
    pub fn bench_with<C, I, O>(
        &mut self,
        name: &str,
        notes: &str,
        ctx: &mut C,
        mut setup: impl FnMut(&mut C) -> I,
        mut routine: impl FnMut(&mut C, I) -> O,
        mut teardown: impl FnMut(&mut C, O),
    ) {
        if !self.begin(name) {
            return;
        }
        let mut once = || {
            let input = black_box(setup(ctx));
            let start = Instant::now();
            let output = black_box(routine(ctx, input));
            let elapsed = start.elapsed();
            teardown(ctx, output);
            elapsed
        };
        let per_op = self.warm_up(&mut once);
        let samples = self.sample_count(per_op);
        let times = (0..samples).map(|_| once().as_nanos() as f64).collect();
        self.report(name, notes, samples, times);
    }

    fn begin(&mut self, name: &str) -> bool {
        let valid = name.contains('/')
            && name.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            });
        assert!(valid, "benchmark name `{name}` must look like group/case");
        assert!(
            self.seen.insert(name.to_string()),
            "duplicate benchmark name `{name}`"
        );
        self.enabled(name)
    }

    /// Runs `once` for a tenth of the target time (at least 3 calls) and returns the fastest
    /// call.
    fn warm_up(&self, mut once: impl FnMut() -> Duration) -> Duration {
        let start = Instant::now();
        let mut best = Duration::MAX;
        let mut calls = 0;
        while calls < 3 || start.elapsed() < self.target / 10 {
            best = best.min(once());
            calls += 1;
        }
        best
    }

    fn sample_count(&self, per_sample: Duration) -> usize {
        let fit = self.target.as_nanos() / per_sample.as_nanos().max(1);
        (fit as usize).clamp(MIN_SAMPLES, MAX_SAMPLES)
    }

    fn report(&self, name: &str, notes: &str, iterations: usize, mut times: Vec<f64>) {
        times.sort_by(f64::total_cmp);
        let rank = |q: f64| times[((times.len() as f64 * q).ceil() as usize).max(1) - 1];
        let (min, median, p95) = (times[0], rank(0.5), rank(0.95));
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        println!(
            "{{\"suite\":{},\"name\":{},\"iterations\":{iterations},\"min_ns\":{min:.1},\
             \"median_ns\":{median:.1},\"p95_ns\":{p95:.1},\"mean_ns\":{mean:.1},\"notes\":{}}}",
            json_string(self.suite),
            json_string(name),
            json_string(notes),
        );
        eprintln!(
            "{:<12} {name:<48} median {median:>14.1} ns  p95 {p95:>14.1} ns  ({iterations} iters)",
            self.suite
        );
    }
}

fn usage(message: &str) -> ! {
    eprintln!("error: {message}\nusage: bench_<name> [--quick] [--filter <substring>]");
    std::process::exit(2);
}

fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
