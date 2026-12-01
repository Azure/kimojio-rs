// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::cell::Cell;
use std::future::Future;
use std::hint::black_box;
use std::rc::Rc;
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion};
use kimojio::operations;

struct Measurement {
    elapsed: Duration,
    competing_nops: u64,
}

fn measure(work: impl Future<Output = Duration> + 'static, competing: bool) -> Measurement {
    kimojio::run(0, async move {
        let background = competing.then(|| {
            let stop = Rc::new(Cell::new(false));
            let worker_stop = stop.clone();
            let task = operations::spawn_task(async move {
                let mut completed = 0;
                while !worker_stop.get() {
                    operations::nop().await.unwrap();
                    completed += 1;
                }
                completed
            });
            (stop, task)
        });
        if background.is_some() {
            // Let the peer submit its first NOP before the foreground starts.
            operations::yield_io().await;
        }

        let elapsed = work.await;

        let competing_nops = if let Some((stop, task)) = background {
            stop.set(true);
            let completed = task.await.unwrap();
            assert!(completed > 0, "the competing task must make progress");
            completed
        } else {
            0
        };
        Measurement {
            elapsed,
            competing_nops,
        }
    })
    .expect("runtime stopped before the benchmark completed")
    .unwrap()
}

async fn round_trip(iters: u64, nops: usize, scoped: bool) -> Duration {
    let start = Instant::now();
    for i in 0..iters {
        if scoped {
            operations::io_scope(async || {
                for _ in 0..nops {
                    operations::nop().await.unwrap();
                }
                black_box(i);
            })
            .await;
        } else {
            for _ in 0..nops {
                operations::nop().await.unwrap();
            }
            black_box(i);
        }
    }
    start.elapsed()
}

async fn scope_exit(iters: u64, nops: usize) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        // Exclude I/O preparation and scheduling, but include scope teardown.
        // Each sample also includes the same pair of clock observations.
        let start = operations::io_scope(async || {
            for _ in 0..nops {
                operations::nop().await.unwrap();
            }
            Instant::now()
        })
        .await;
        elapsed += start.elapsed();
    }
    elapsed
}

fn main() {
    // Fixed work makes enter_stats reports comparable without Criterion's
    // adaptive iteration counts. Keep this instrumentation out of timed builds.
    if let Ok(iters) = std::env::var("KIMOJIO_SCOPE_BENCH_ITERS") {
        let iters: u64 = iters.parse().expect("expected an unsigned iteration count");
        assert!(iters > 0);
        for nops in [0, 1, 8] {
            println!("scope_round_trip/{nops}: {iters} iterations");
            let result = measure(round_trip(iters, nops, true), false);
            println!("elapsed: {:?}", result.elapsed);
        }
        for nops in [1, 8] {
            println!("unscoped_control/{nops}: {iters} iterations");
            let result = measure(round_trip(iters, nops, false), false);
            println!("elapsed: {:?}", result.elapsed);
        }
        for nops in [1, 8] {
            for scoped in [true, false] {
                println!("competing_nops/{nops}/scoped={scoped}: {iters} iterations");
                let result = measure(round_trip(iters, nops, scoped), true);
                println!(
                    "elapsed: {:?}, competing_nops: {}",
                    result.elapsed, result.competing_nops
                );
            }
            println!("competing_exit_only/{nops}: {iters} iterations");
            let result = measure(scope_exit(iters, nops), true);
            println!(
                "elapsed: {:?}, competing_nops: {}",
                result.elapsed, result.competing_nops
            );
        }
        return;
    }

    let mut criterion = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3))
        .sample_size(60)
        .configure_from_args();

    let mut group = criterion.benchmark_group("io_scope");
    for nops in [0, 1, 8] {
        group.bench_with_input(BenchmarkId::new("round_trip", nops), &nops, |b, &nops| {
            b.iter_custom(|iters| measure(round_trip(iters, nops, true), false).elapsed)
        });
    }
    for nops in [1, 8] {
        group.bench_with_input(
            BenchmarkId::new("unscoped_control", nops),
            &nops,
            |b, &nops| {
                b.iter_custom(|iters| measure(round_trip(iters, nops, false), false).elapsed)
            },
        );
        group.bench_with_input(BenchmarkId::new("exit_only", nops), &nops, |b, &nops| {
            b.iter_custom(|iters| measure(scope_exit(iters, nops), false).elapsed)
        });
    }
    group.finish();

    // Both foreground variants await real I/O, allowing the cooperative peer
    // to run. An empty-scope loop would instead starve it.
    let mut group = criterion.benchmark_group("io_scope_competing_nops");
    for nops in [1, 8] {
        group.bench_with_input(BenchmarkId::new("round_trip", nops), &nops, |b, &nops| {
            b.iter_custom(|iters| measure(round_trip(iters, nops, true), true).elapsed)
        });
        group.bench_with_input(
            BenchmarkId::new("unscoped_control", nops),
            &nops,
            |b, &nops| b.iter_custom(|iters| measure(round_trip(iters, nops, false), true).elapsed),
        );
        group.bench_with_input(BenchmarkId::new("exit_only", nops), &nops, |b, &nops| {
            b.iter_custom(|iters| measure(scope_exit(iters, nops), true).elapsed)
        });
    }
    group.finish();
    criterion.final_summary();
}
