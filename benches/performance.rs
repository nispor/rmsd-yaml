// SPDX-License-Identifier: Apache-2.0

//! Release-mode benchmark with linear-scaling regression checks.
//!
//! Run with `cargo bench --bench performance`. The large workload in
//! each pair is 4x the small workload, so linear parsing/serialization
//! should take about 4x as long. A quadratic regression takes about
//! 16x as long. The threshold leaves generous headroom for noisy CI
//! runners while still catching complexity regressions.

use std::{
    hint::black_box,
    process::ExitCode,
    time::{Duration, Instant},
};

use rmsd_yaml::{Value, from_str, to_string};
use serde::{Deserialize, Serialize};

/// Maximum allowed ratio between the large (4x input) and small
/// workload medians. Linear scaling is ~4x; quadratic is ~16x.
const MAX_SCALING_RATIO: f64 = 9.0;
/// Generous absolute cap for the large workloads to catch severe
/// slowdowns even when the scaling ratio is not obviously quadratic.
const MAX_LARGE_CASE_MS: f64 = 2_000.0;
const ITERATIONS: usize = 5;

#[derive(Debug, Deserialize, Serialize)]
struct Record {
    id: u64,
    name: String,
    enabled: bool,
    weight: f64,
    tags: Vec<String>,
}

fn median_time(mut f: impl FnMut()) -> Duration {
    // Warm up allocator and caches.
    f();
    let mut samples = [Duration::ZERO; ITERATIONS];
    for sample in &mut samples {
        let start = Instant::now();
        f();
        *sample = start.elapsed();
    }
    samples.sort();
    samples[ITERATIONS / 2]
}

fn check_scaling(
    name: &str,
    failures: &mut Vec<String>,
    small_bytes: usize,
    large_bytes: usize,
    small: impl FnMut(),
    large: impl FnMut(),
) {
    let small_time = median_time(small);
    let large_time = median_time(large);
    let small_ms = small_time.as_secs_f64() * 1000.0;
    let large_ms = large_time.as_secs_f64() * 1000.0;
    let ratio = large_ms / small_ms.max(f64::MIN_POSITIVE);
    let passed = ratio <= MAX_SCALING_RATIO && large_ms <= MAX_LARGE_CASE_MS;
    let large_mib_s =
        large_bytes as f64 / (1024.0 * 1024.0) / large_time.as_secs_f64();
    println!(
        "{status:<4} {name:<32} small={small_ms:>8.2} ms \
         large={large_ms:>8.2} ms ({large_mib_s:>6.1} MiB/s) \
         ratio={ratio:>5.2}x (limit {MAX_SCALING_RATIO:.1}x)",
        status = if passed { "PASS" } else { "FAIL" },
    );
    if !passed {
        failures.push(format!(
            "{name}: small={small_ms:.2} ms ({small_bytes} B), \
             large={large_ms:.2} ms ({large_bytes} B), ratio={ratio:.2}x \
             (limit {MAX_SCALING_RATIO:.1}x), large \
             limit={MAX_LARGE_CASE_MS:.0} ms"
        ));
    }
}

fn block_map_entries(n: usize) -> String {
    let mut input = String::new();
    for i in 0..n {
        input.push_str(&format!("key_{i}: value_{i}\n"));
    }
    input
}

fn flow_map_entries(n: usize) -> String {
    let mut input = String::from("{");
    for i in 0..n {
        if i > 0 {
            input.push_str(", ");
        }
        input.push_str(&format!("key_{i}: value_{i}"));
    }
    input.push_str("}\n");
    input
}

fn flow_sequence_entries(n: usize) -> String {
    let mut input = String::from("[");
    for i in 0..n {
        if i > 0 {
            input.push_str(", ");
        }
        input.push_str(&format!("item_{i}"));
    }
    input.push_str("]\n");
    input
}

fn record_sequence(n: usize) -> String {
    let mut input = String::new();
    for i in 0..n {
        input.push_str(&format!(
            "- id: {i}\n  name: item_{i}\n  enabled: true\n  weight: 12.5\n  \
             tags: [alpha, beta]\n"
        ));
    }
    input
}

fn parse_value_case(
    name: &str,
    failures: &mut Vec<String>,
    small_input: &str,
    large_input: &str,
) {
    check_scaling(
        name,
        failures,
        small_input.len(),
        large_input.len(),
        || {
            let value: Value = from_str(black_box(small_input)).unwrap();
            black_box(value);
        },
        || {
            let value: Value = from_str(black_box(large_input)).unwrap();
            black_box(value);
        },
    );
}

fn main() -> ExitCode {
    let block_map_small = block_map_entries(4_000);
    let block_map_large = block_map_entries(16_000);
    let flow_map_small = flow_map_entries(4_000);
    let flow_map_large = flow_map_entries(16_000);
    let flow_seq_small = flow_sequence_entries(4_000);
    let flow_seq_large = flow_sequence_entries(16_000);
    let records_small = record_sequence(1_000);
    let records_large = record_sequence(4_000);

    let mut failures = Vec::new();
    println!(
        "release benchmark, median of {ITERATIONS} runs after warmup; large \
         input = 4x small input"
    );

    parse_value_case(
        "parse block map -> Value",
        &mut failures,
        &block_map_small,
        &block_map_large,
    );
    parse_value_case(
        "parse flow map -> Value",
        &mut failures,
        &flow_map_small,
        &flow_map_large,
    );
    parse_value_case(
        "parse flow seq -> Value",
        &mut failures,
        &flow_seq_small,
        &flow_seq_large,
    );

    check_scaling(
        "parse records -> Vec<Record>",
        &mut failures,
        records_small.len(),
        records_large.len(),
        || {
            let records: Vec<Record> =
                from_str(black_box(&records_small)).unwrap();
            black_box(records);
        },
        || {
            let records: Vec<Record> =
                from_str(black_box(&records_large)).unwrap();
            black_box(records);
        },
    );

    let block_map_small_value: Value = from_str(&block_map_small).unwrap();
    let block_map_large_value: Value = from_str(&block_map_large).unwrap();
    check_scaling(
        "serialize block map Value",
        &mut failures,
        block_map_small.len(),
        block_map_large.len(),
        || {
            let dumped = to_string(black_box(&block_map_small_value)).unwrap();
            black_box(dumped);
        },
        || {
            let dumped = to_string(black_box(&block_map_large_value)).unwrap();
            black_box(dumped);
        },
    );

    let records_small_value: Vec<Record> = from_str(&records_small).unwrap();
    let records_large_value: Vec<Record> = from_str(&records_large).unwrap();
    check_scaling(
        "serialize Vec<Record>",
        &mut failures,
        records_small.len(),
        records_large.len(),
        || {
            let dumped = to_string(black_box(&records_small_value)).unwrap();
            black_box(dumped);
        },
        || {
            let dumped = to_string(black_box(&records_large_value)).unwrap();
            black_box(dumped);
        },
    );

    if failures.is_empty() {
        println!("all performance checks passed");
        ExitCode::SUCCESS
    } else {
        eprintln!("performance regression detected:");
        for failure in &failures {
            eprintln!("  - {failure}");
        }
        ExitCode::FAILURE
    }
}
