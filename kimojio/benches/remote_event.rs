// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Run with `taskset -c 6,8 cargo bench -p kimojio --bench remote_event`.
//! Use two separate cores, not siblings on one core.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use kimojio::operations;
use rustix::{
    event::{EventfdFlags, eventfd},
    thread::{CpuSet, sched_getaffinity, sched_setaffinity},
    time::{ClockId, clock_gettime},
};

fn pin(cpu: usize) {
    let mut set = CpuSet::new();
    set.set(cpu);
    sched_setaffinity(None, &set).unwrap();
}

fn cpu_time() -> Duration {
    let t = clock_gettime(ClockId::ThreadCPUTime);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

fn measure_read() {
    let fd = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC).unwrap();
    let mut elapsed = Duration::ZERO;
    let mut overhead = Duration::ZERO;
    for _ in 0..100_000 {
        assert_eq!(rustix::io::write(&fd, &1_u64.to_ne_bytes()).unwrap(), 8);
        overhead += Instant::now().elapsed();
        let start = Instant::now();
        let mut buf = [0; 8];
        let result = rustix::io::read(&fd, &mut buf);
        elapsed += start.elapsed();
        assert_eq!(result.unwrap(), 8);
        assert_eq!(u64::from_ne_bytes(buf), 1);
    }
    println!(
        "ready eventfd read: {:.1} ns",
        elapsed.saturating_sub(overhead).as_nanos() as f64 / 100_000.0
    );
}

async fn measure_wakes(producer_cpu: usize, count: usize, delay: Duration) {
    let (sender, mut receiver) = operations::remote_event();
    let requested = Arc::new(AtomicUsize::new(0));
    let requests = requested.clone();
    let warmup = count / 10;
    let worker = std::thread::spawn(move || {
        pin(producer_cpu);
        for i in 1..=warmup + count {
            while requests.load(Ordering::Acquire) != i {
                std::hint::spin_loop();
            }
            // Let the runtime enter the kernel before posting the next event.
            let start = Instant::now();
            while start.elapsed() < delay {
                std::hint::spin_loop();
            }
            sender.notify().unwrap();
        }
    });
    for i in 1..=warmup {
        requested.store(i, Ordering::Release);
        receiver.wait().await.unwrap();
    }
    let start = Instant::now();
    let cpu = cpu_time();
    for i in warmup + 1..=warmup + count {
        requested.store(i, Ordering::Release);
        receiver.wait().await.unwrap();
    }
    let used = cpu_time() - cpu;
    let elapsed = start.elapsed();
    worker.join().unwrap();
    println!(
        "delay={} ns, wakes={}, runtime CPU={:.1} ns/wake, round trip including delay={:.1} ns",
        delay.as_nanos(),
        count,
        used.as_nanos() as f64 / count as f64,
        elapsed.as_nanos() as f64 / count as f64
    );
}

fn main() {
    // Nextest expects an empty list from benchmarks with no libtest cases.
    if std::env::args_os().any(|arg| arg == "--list") {
        return;
    }

    let set = sched_getaffinity(None).unwrap();
    let mut cpus = (0..CpuSet::MAX_CPU).filter(|&cpu| set.is_set(cpu));
    let first = cpus.next().unwrap();
    let Some(last) = cpus.next_back() else {
        eprintln!("Skipping remote event benchmark. Allow at least two CPUs.");
        return;
    };
    pin(first);
    if !std::env::args().any(|arg| arg == "--wakes-only") {
        measure_read();
    }
    kimojio::run(0, async move {
        measure_wakes(last, 20_000, Duration::from_micros(15)).await;
        measure_wakes(last, 50_000, Duration::ZERO).await;
    })
    .unwrap()
    .unwrap();
}
