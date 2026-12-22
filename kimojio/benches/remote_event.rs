// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Run with `taskset -c 6,8 cargo bench -p kimojio --bench remote_event`.
//! Use two separate cores, not siblings on one core.

use std::{
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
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

// Post after polling the wait so the runtime must dispatch it. No other
// thread or kernel wakeup contributes to the registration scaling measurement.
async fn measure_dispatch() {
    let (tx, mut rx) = operations::remote_event().unwrap();
    for count in [0, 3, 63, 4095, 0] {
        let mut others: Vec<_> = (0..count)
            .map(|_| operations::remote_event().unwrap())
            .collect();
        for active in [false, true] {
            let mut parked = Vec::with_capacity(count);
            if active {
                for (_, receiver) in &mut others {
                    let mut wait = Box::pin(receiver.wait());
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(wait.as_mut().poll(&mut cx).is_pending());
                    parked.push(wait);
                }
            }
            let start = Instant::now();
            for _ in 0..5_000 {
                let mut wait = std::pin::pin!(rx.wait());
                let mut posted = false;
                poll_fn(|cx| match wait.as_mut().poll(cx) {
                    Poll::Pending => {
                        assert!(!posted);
                        posted = true;
                        tx.notify().unwrap();
                        Poll::Pending
                    }
                    Poll::Ready(result) => {
                        assert!(posted);
                        result.unwrap();
                        Poll::Ready(())
                    }
                })
                .await;
            }
            println!(
                "registered={}, waiting={}, notify-to-resume={:.1} ns",
                count + 1,
                parked.len() + 1,
                start.elapsed().as_nanos() as f64 / 5_000.0
            );
        }
    }
}

async fn measure_wakes(producer_cpu: usize, count: usize, delay: Duration) {
    let (sender, mut receiver) = operations::remote_event().unwrap();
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

fn measure_invoke(cpu: usize) {
    let mut runtime = kimojio::Runtime::new(0, kimojio::configuration::Configuration::new());
    let handle = runtime.get_handle();
    let (done, finished) = futures::channel::oneshot::channel();
    let worker = std::thread::spawn(move || {
        pin(cpu);
        let client = handle.open_channel_sync(async |n: u64| n + 1).unwrap();
        for n in 0..1000 {
            assert_eq!(client.invoke(n).unwrap(), n + 1);
        }
        let count = 20_000;
        let start = Instant::now();
        for n in 0..count {
            assert_eq!(client.invoke(n).unwrap(), n + 1);
        }
        let elapsed = start.elapsed();
        drop(client);
        done.send(()).unwrap();
        elapsed.as_nanos() as f64 / count as f64
    });
    runtime.block_on(finished).unwrap().unwrap().unwrap();
    println!(
        "blocking invoke round trip: {:.1} ns",
        worker.join().unwrap()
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
    if std::env::args().any(|arg| arg == "--invoke-only") {
        measure_invoke(last);
        return;
    }
    let wakes_only = std::env::args().any(|arg| arg == "--wakes-only");
    if !wakes_only {
        measure_read();
        measure_invoke(last);
    }
    kimojio::run(0, async move {
        measure_wakes(last, 20_000, Duration::from_micros(15)).await;
        measure_wakes(last, 50_000, Duration::ZERO).await;
        if !wakes_only {
            measure_dispatch().await;
        }
    })
    .unwrap()
    .unwrap();
}
