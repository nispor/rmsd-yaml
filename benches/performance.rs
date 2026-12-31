// SPDX-License-Identifier: Apache-2.0

//! Release-mode benchmark comparing `rmsd_yaml` with `serde_yaml`.
//!
//! Run with `cargo bench --bench performance`. Each workload is measured
//! for 10 rounds. A round fails if parsing throughput is below 30% of
//! `serde_yaml`, or serialization throughput is below 150% of
//! `serde_yaml`. Five or more failing rounds out of 10 fail the check.

use std::{
    hint::black_box,
    process::ExitCode,
    time::{Duration, Instant},
};

use rmsd_yaml::{Value, from_str, to_string};
use serde::{Deserialize, Serialize};

const ROUNDS: usize = 10;
const FAILURES_ALLOWED: usize = 4;
const SAMPLES_PER_ROUND: usize = 3;

/// Parsing must be at least this fraction of `serde_yaml` throughput.
const MIN_PARSE_SPEEDUP: f64 = 0.30;
/// Serialization must be at least this multiple of `serde_yaml` throughput.
const MIN_SERIALIZE_SPEEDUP: f64 = 1.50;

#[derive(Debug, Deserialize, Serialize)]
struct Record {
    id: u64,
    name: String,
    enabled: bool,
    weight: f64,
    tags: Vec<String>,
}

#[derive(Clone, Copy)]
enum Target {
    Parse,
    Serialize,
}

impl Target {
    fn min_speedup(self) -> f64 {
        match self {
            Self::Parse => MIN_PARSE_SPEEDUP,
            Self::Serialize => MIN_SERIALIZE_SPEEDUP,
        }
    }
}

fn median_sample(mut f: impl FnMut()) -> Duration {
    let mut samples = [Duration::ZERO; SAMPLES_PER_ROUND];
    for sample in &mut samples {
        let start = Instant::now();
        f();
        *sample = start.elapsed();
    }
    samples.sort();
    samples[SAMPLES_PER_ROUND / 2]
}

fn run_check(
    name: &str,
    target: Target,
    current: &mut impl FnMut(),
    serde_yaml: &mut impl FnMut(),
) -> bool {
    // Warm up allocator and caches once before the measured rounds.
    current();
    serde_yaml();

    let mut speedups = Vec::with_capacity(ROUNDS);
    for round in 0..ROUNDS {
        // Alternate measurement order to reduce ordering bias.
        let (current_time, serde_time) = if round % 2 == 0 {
            let current = median_sample(&mut *current);
            let serde = median_sample(&mut *serde_yaml);
            (current, serde)
        } else {
            let serde = median_sample(&mut *serde_yaml);
            let current = median_sample(&mut *current);
            (current, serde)
        };
        speedups.push(serde_time.as_secs_f64() / current_time.as_secs_f64());
    }

    let min_speedup = target.min_speedup();
    let failures = speedups
        .iter()
        .filter(|&&speedup| speedup < min_speedup)
        .count();
    let passed = failures <= FAILURES_ALLOWED;
    let mut sorted = speedups.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let median = sorted[ROUNDS / 2];
    let worst = sorted[0];
    println!(
        "{status:<4} {name:<32} failures={failures:>2}/{ROUNDS} \
         median={median:>5.2}x worst={worst:>5.2}x (threshold \
         {min_speedup:>4.2}x)",
        status = if passed { "PASS" } else { "FAIL" },
    );
    if !passed {
        eprintln!(
            "  {name}: round speedups {:?}",
            speedups
                .iter()
                .map(|speedup| format!("{speedup:.2}x"))
                .collect::<Vec<_>>()
        );
    }
    passed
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

fn main() -> ExitCode {
    let block_map = block_map_entries(16_000);
    let flow_map = flow_map_entries(16_000);
    let flow_sequence = flow_sequence_entries(16_000);
    let records = record_sequence(4_000);

    let block_map_value: Value = from_str(&block_map).unwrap();
    let serde_block_map_value: serde_yaml::Value =
        serde_yaml::from_str(&block_map).unwrap();
    let records_value: Vec<Record> = from_str(&records).unwrap();
    let serde_records_value: Vec<Record> =
        serde_yaml::from_str(&records).unwrap();

    println!(
        "release benchmark: {ROUNDS} rounds, median of {SAMPLES_PER_ROUND} \
         samples per round, compared with serde_yaml; failure when failures > \
         {FAILURES_ALLOWED}"
    );

    let mut passed = true;

    passed &= run_check(
        "parse block map -> Value",
        Target::Parse,
        &mut || {
            let value: Value = from_str(black_box(&block_map)).unwrap();
            black_box(value);
        },
        &mut || {
            let value: serde_yaml::Value =
                serde_yaml::from_str(black_box(&block_map)).unwrap();
            black_box(value);
        },
    );
    passed &= run_check(
        "parse flow map -> Value",
        Target::Parse,
        &mut || {
            let value: Value = from_str(black_box(&flow_map)).unwrap();
            black_box(value);
        },
        &mut || {
            let value: serde_yaml::Value =
                serde_yaml::from_str(black_box(&flow_map)).unwrap();
            black_box(value);
        },
    );
    passed &= run_check(
        "parse flow seq -> Value",
        Target::Parse,
        &mut || {
            let value: Value = from_str(black_box(&flow_sequence)).unwrap();
            black_box(value);
        },
        &mut || {
            let value: serde_yaml::Value =
                serde_yaml::from_str(black_box(&flow_sequence)).unwrap();
            black_box(value);
        },
    );
    passed &= run_check(
        "parse records -> Vec<Record>",
        Target::Parse,
        &mut || {
            let value: Vec<Record> = from_str(black_box(&records)).unwrap();
            black_box(value);
        },
        &mut || {
            let value: Vec<Record> =
                serde_yaml::from_str(black_box(&records)).unwrap();
            black_box(value);
        },
    );
    passed &= run_check(
        "serialize block map Value",
        Target::Serialize,
        &mut || {
            let dumped = to_string(black_box(&block_map_value)).unwrap();
            black_box(dumped);
        },
        &mut || {
            let dumped =
                serde_yaml::to_string(black_box(&serde_block_map_value))
                    .unwrap();
            black_box(dumped);
        },
    );
    passed &= run_check(
        "serialize Vec<Record>",
        Target::Serialize,
        &mut || {
            let dumped = to_string(black_box(&records_value)).unwrap();
            black_box(dumped);
        },
        &mut || {
            let dumped =
                serde_yaml::to_string(black_box(&serde_records_value)).unwrap();
            black_box(dumped);
        },
    );

    if passed {
        println!("all performance checks passed");
        ExitCode::SUCCESS
    } else {
        eprintln!("performance regression detected");
        ExitCode::FAILURE
    }
}
