// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! Explore the reachable states of three reusable lock users. Each edge runs
//! against real futures, including edges back to states already explored.
//! A poll runs to suspension; callbacks that reenter the lock are separate tests.
//! Keep the complete search under a second by bounding the state, not by
//! cutting off the search at a machine-dependent point.

use super::{LockCore, WaitList};
use crate::{
    TimeoutError, operations,
    test_support::{WakeCount, poll_counted},
};
use std::{
    cell::Cell,
    collections::{HashSet, VecDeque},
    future::poll_fn,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    task::Poll,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Request {
    Lock,
    Deadline,
    Read,
    Write,
    Upgrade,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Slot {
    #[default]
    Idle,
    Waiting(Request),
    Reading,
    Writing,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Start(usize, Request),
    Poll(usize),
    Drop(usize),
    CancelScope(usize),
    Advance(u8),
}

#[derive(Clone, Copy)]
struct Scenario {
    requests: &'static [Request],
    // Absolute ticks from the start of each replay, one deadline per slot.
    deadlines: Option<[u8; 3]>,
}

// A pending request absent from its queue has been notified. Scope cancellation
// wakes a task but does not unlink its wait until it polls or drops the future.
#[derive(Clone, Default)]
struct Model {
    slots: [Slot; 3],
    readers: Vec<usize>,
    writers: Vec<usize>,
    canceled: [bool; 3],
    now: u8,
    timer_yielded: [bool; 3],
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct TaskKey {
    deadline: Option<u8>,
    slot: Slot,
    position: Option<usize>,
    canceled: bool,
    timer_yielded: bool,
}

impl Model {
    // Task names do not affect the lock. Keep each task's deadline and queue
    // position attached to it so only equivalent permutations compare equal.
    fn key(&self, scenario: Scenario) -> (u8, [TaskKey; 3]) {
        let mut tasks = [0, 1, 2].map(|i| {
            let queue = if self.slots[i] == Slot::Waiting(Request::Read) {
                &self.readers
            } else {
                &self.writers
            };
            TaskKey {
                deadline: scenario.deadlines.map(|times| times[i]),
                slot: self.slots[i],
                position: queue.iter().position(|&id| id == i),
                canceled: self.canceled[i],
                timer_yielded: self.timer_yielded[i],
            }
        });
        tasks.sort_unstable();
        (self.now, tasks)
    }

    fn steps(&self, scenario: Scenario) -> Vec<Step> {
        let mut steps = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            match slot {
                Slot::Idle => {
                    for &request in scenario.requests {
                        steps.push(Step::Start(i, request));
                    }
                }
                Slot::Reading => {
                    steps.push(Step::Poll(i)); // Upgrade.
                    steps.push(Step::Drop(i));
                }
                Slot::Writing => steps.push(Step::Drop(i)),
                Slot::Waiting(_) => {
                    // A combinator may poll a sibling that was not notified.
                    steps.push(Step::Poll(i));
                    steps.push(Step::Drop(i));
                    if !self.canceled[i] {
                        steps.push(Step::CancelScope(i));
                    }
                }
            }
        }
        if let Some(times) = scenario.deadlines
            && let Some(next) = times.into_iter().filter(|&t| t > self.now).min()
        {
            steps.push(Step::Advance(next));
        }
        steps
    }

    fn notified(&self, i: usize, scenario: Scenario) -> bool {
        let Slot::Waiting(request) = self.slots[i] else {
            return false;
        };
        self.canceled[i]
            || (!self.readers.contains(&i) && !self.writers.contains(&i))
            || (request == Request::Deadline
                && scenario.deadlines.is_some_and(|times| self.now >= times[i]))
    }

    fn release(&mut self, i: usize) {
        let previous = std::mem::take(&mut self.slots[i]);
        let writing = self.slots.contains(&Slot::Writing);
        let reading = self.slots.contains(&Slot::Reading);
        match previous {
            Slot::Writing if self.writers.is_empty() => self.readers.clear(),
            Slot::Writing => {
                self.writers.remove(0);
            }
            Slot::Reading if !reading => self.writers.clear(),
            Slot::Waiting(request) => {
                self.readers.retain(|&id| id != i);
                self.writers.retain(|&id| id != i);
                // A canceled waiter passes on a usable notification. A writer
                // also releases readers that lost the original wake to it.
                if !writing {
                    self.readers.clear();
                    if !reading && request != Request::Read {
                        self.writers.clear();
                    }
                }
            }
            _ => {}
        }
        self.canceled[i] = false;
        self.timer_yielded[i] = false;
    }

    fn transition(&mut self, step: Step, scenario: Scenario) -> Result<(), TimeoutError> {
        let (i, request) = match step {
            Step::Start(i, request) => (i, request),
            Step::Poll(i) if self.canceled[i] => {
                self.release(i);
                return Err(TimeoutError::Canceled);
            }
            Step::Poll(i) => match self.slots[i] {
                Slot::Reading => {
                    self.release(i);
                    (i, Request::Upgrade)
                }
                Slot::Waiting(request) => (i, request),
                _ => unreachable!(),
            },
            Step::Drop(i) => {
                self.release(i);
                return Ok(());
            }
            Step::CancelScope(i) => {
                self.canceled[i] = true;
                return Ok(());
            }
            Step::Advance(time) => {
                self.now = time;
                return Ok(());
            }
        };

        let read = request == Request::Read;
        let available =
            !self.slots.contains(&Slot::Writing) && (read || !self.slots.contains(&Slot::Reading));
        let queue = if read {
            &mut self.readers
        } else {
            &mut self.writers
        };
        if available {
            queue.retain(|&id| id != i);
            self.slots[i] = if read { Slot::Reading } else { Slot::Writing };
            self.timer_yielded[i] = false;
            return Ok(());
        }
        if request == Request::Deadline
            && scenario.deadlines.is_some_and(|times| self.now >= times[i])
        {
            // A registered virtual timer yields once on observing expiry.
            if self.slots[i] == Slot::Idle || self.timer_yielded[i] {
                self.release(i);
                return Err(TimeoutError::Timeout);
            }
            self.timer_yielded[i] = true;
        }
        if !queue.contains(&i) {
            queue.push(i);
        }
        self.slots[i] = Slot::Waiting(request);
        Ok(())
    }

    // When both arms of select! are ready, transition() models the wait
    // winning. If the timer wins, dropping the wait passes on its wake before
    // the timed task rechecks whether it can acquire the lock.
    fn timer_alternative(&self, step: Step) -> Option<(Model, Result<(), TimeoutError>)> {
        let Step::Poll(i) = step else { return None };
        if !self.timer_yielded[i] {
            return None;
        }
        let available = !self.slots.contains(&Slot::Writing);
        if !(self.canceled[i] || (available && self.writers.iter().any(|&id| id != i))) {
            return None;
        }
        let mut next = self.clone();
        next.release(i);
        if available {
            next.slots[i] = Slot::Writing;
            Some((next, Ok(())))
        } else {
            Some((next, Err(TimeoutError::Timeout)))
        }
    }
}

// Pause with each guard live. Dropping the future releases it; polling a
// paused reader consumes its guard and starts an upgrade.
async fn acquire(
    request: Request,
    mutex: &LockCore<(), ()>,
    rw: &LockCore<(), WaitList>,
    slot: &Cell<Slot>,
    deadline: Option<Instant>,
) -> Result<(), TimeoutError> {
    slot.set(Slot::Waiting(request));
    match request {
        Request::Lock | Request::Deadline => {
            let _guard = if request == Request::Lock {
                mutex.lock().await?
            } else {
                mutex.lock_with_deadline(deadline).await?
            };
            slot.set(Slot::Writing);
            futures::pending!();
        }
        Request::Read | Request::Write => {
            let _writer = if request == Request::Write {
                rw.lock_write().await?
            } else {
                let reader = rw.lock_read().await?;
                slot.set(Slot::Reading);
                futures::pending!();
                slot.set(Slot::Waiting(Request::Upgrade));
                reader.upgrade().await?
            };
            slot.set(Slot::Writing);
            futures::pending!();
        }
        Request::Upgrade => unreachable!(),
    }
    Ok(())
}

// Replays are disposable. Drain the actual queues to verify their order, even
// on a transition that appears to leave the model unchanged.
fn check_queue(
    queue: &WaitList,
    order: &[usize],
    canceled: &[bool; 3],
    wakes: &[Arc<WakeCount>; 3],
    path: &[Step],
) {
    for &i in order {
        assert!(queue.wake_one(), "missing waiter {i}: {path:?}");
        for (j, wake) in wakes.iter().enumerate() {
            assert_eq!(
                wake.0.swap(0, Ordering::SeqCst),
                usize::from(i == j && !canceled[i]),
                "expected waiter {i}, checking wake {j}: {path:?}"
            );
        }
    }
    assert!(!queue.any_waiting(), "unexpected waiter: {path:?}");
}

fn replay(
    scenario: Scenario,
    path: &[Step],
    expected: &Model,
    result: Result<(), TimeoutError>,
    alternative: Option<&(Model, Result<(), TimeoutError>)>,
) {
    let mutex = LockCore::new((), ());
    let rw = LockCore::new((), WaitList::new());
    let slots = [const { Cell::new(Slot::Idle) }; 3];
    let wakes = [(); 3].map(|_| Arc::new(WakeCount::default()));
    let cancel = Cell::new(false);
    let start = crate::clock_now();
    let mut tasks = [None, None, None];
    let mut outcome = Ok(());
    for &step in path {
        outcome = Ok(());
        let i = match step {
            Step::Start(i, request) => {
                let deadline = scenario
                    .deadlines
                    .map(|times| start + Duration::from_secs(times[i].into()));
                let operation = acquire(request, &mutex, &rw, &slots[i], deadline);
                let signal = &cancel;
                tasks[i] = Some(Box::pin(operations::io_scope(async move || {
                    let mut operation = pin!(operation);
                    poll_fn(|cx| {
                        if signal.replace(false) {
                            operations::io_scope_cancel();
                            Poll::Pending
                        } else {
                            operation.as_mut().poll(cx)
                        }
                    })
                    .await
                })));
                i
            }
            Step::Poll(i) => i,
            Step::CancelScope(i) => {
                cancel.set(true);
                i
            }
            Step::Drop(i) => {
                tasks[i] = None;
                slots[i].set(Slot::Idle);
                continue;
            }
            Step::Advance(time) => {
                #[cfg(feature = "virtual-clock")]
                operations::virtual_clock_advance_to(start + Duration::from_secs(time.into()));
                #[cfg(not(feature = "virtual-clock"))]
                unreachable!("virtual time {time}");
                #[cfg(feature = "virtual-clock")]
                continue;
            }
        };
        if !cancel.get() {
            wakes[i].0.store(0, Ordering::SeqCst);
        }
        if let Poll::Ready(done) = poll_counted(tasks[i].as_mut().unwrap().as_mut(), &wakes[i]) {
            outcome = done;
            tasks[i] = None;
            slots[i].set(Slot::Idle);
        }
    }
    let (actual, writers) = if scenario.requests.contains(&Request::Read) {
        (rw.ownership.get(), &rw.writers)
    } else {
        (mutex.ownership.get(), &mutex.writers)
    };
    let (expected, result) = match alternative {
        Some((other, error))
            if outcome != result || (!writers.any_waiting() && !expected.writers.is_empty()) =>
        {
            (other, *error)
        }
        _ => (expected, result),
    };
    assert_eq!(outcome, result, "{path:?}");
    assert_eq!(slots.each_ref().map(Cell::get), expected.slots, "{path:?}");
    let ownership = if expected.slots.contains(&Slot::Writing) {
        super::WRITER
    } else {
        expected
            .slots
            .iter()
            .filter(|&&s| s == Slot::Reading)
            .count() as isize
    };
    assert_eq!(actual, ownership, "{path:?}");
    for (i, wake) in wakes.iter().enumerate() {
        let notified = wake.0.swap(0, Ordering::SeqCst) != 0;
        if matches!(expected.slots[i], Slot::Waiting(_)) {
            assert_eq!(
                notified,
                expected.notified(i, scenario),
                "wake {i}: {path:?}"
            );
        }
    }
    check_queue(
        &rw.readers,
        &expected.readers,
        &expected.canceled,
        &wakes,
        path,
    );
    check_queue(writers, &expected.writers, &expected.canceled, &wakes, path);
}

fn explore(scenario: Scenario) {
    let mut seen = HashSet::from([Model::default().key(scenario)]);
    let mut work = VecDeque::from([(Model::default(), Vec::new())]);
    let mut races = HashSet::new();
    let mut edges = 0;
    while let Some((state, path)) = work.pop_front() {
        for step in state.steps(scenario) {
            let mut next = state.clone();
            let result = next.transition(step, scenario);
            let mut trace = path.clone();
            trace.push(step);
            edges += 1;
            let alternative = state.timer_alternative(step);
            replay(scenario, &trace, &next, result, alternative.as_ref());
            if let Some((other, _)) = alternative {
                // Require deterministic paths to both states. Replaying this
                // prefix would not reliably produce the same successor.
                races.insert(next.key(scenario));
                races.insert(other.key(scenario));
                continue;
            }
            if seen.insert(next.key(scenario)) {
                work.push_back((next, trace));
            }
        }
    }
    assert!(
        races.is_subset(&seen),
        "{:?}",
        races.difference(&seen).next()
    );
    eprintln!(
        "{:?} {:?}: {} states, {edges} edges",
        scenario.requests,
        scenario.deadlines,
        seen.len()
    );
}

#[crate::test]
async fn mutex_schedules() {
    explore(Scenario {
        requests: &[Request::Lock, Request::Deadline],
        deadlines: None,
    });
}

#[crate::test]
async fn reader_writer_schedules() {
    explore(Scenario {
        requests: &[Request::Read, Request::Write],
        deadlines: None,
    });
}

#[cfg(feature = "virtual-clock")]
#[crate::test]
async fn deadline_schedules() {
    operations::virtual_clock_enable(true);
    // All relative deadline orders up to renaming the three tasks.
    for times in [[1, 1, 1], [1, 1, 2], [1, 2, 2], [1, 2, 3]] {
        explore(Scenario {
            requests: &[Request::Lock, Request::Deadline],
            deadlines: Some(times),
        });
    }
}
