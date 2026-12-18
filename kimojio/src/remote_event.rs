// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    os::fd::AsRawFd,
    rc::Rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicU8, Ordering::AcqRel, Ordering::Acquire, Ordering::Release},
    },
    task::{Poll, Waker},
};

use rustix::event::{EventfdFlags, eventfd};
use rustix_uring::{opcode, types};

use crate::{ChannelError, Errno, HandleTable, Index, OwnedFd, task::TaskState};

/// Creates a coalescing event on the current Kimojio runtime.
///
/// Send the sender to other threads. Keep the receiver on this runtime.
/// A notification means "check for work", not "one item arrived".
/// If you use the event with a queue, publish work before you notify and
/// drain the queue after each successful wait.
///
/// # Panics
///
/// Panics if the runtime cannot create its shared wakeup descriptor.
///
/// ```
/// use kimojio::operations;
///
/// kimojio::run(0, async {
///     let (sender, mut receiver) = operations::remote_event();
///     let worker = std::thread::spawn(move || sender.notify());
///     receiver.wait().await.unwrap();
///     worker.join().unwrap().unwrap();
/// }).unwrap().unwrap();
/// ```
pub fn remote_event() -> (RemoteEventSender, RemoteEventReceiver) {
    let mut state = TaskState::get();
    let events = state
        .remote_events
        .get_or_insert_with(|| Rc::new(RemoteEvents::new()));
    let flags = Arc::new(AtomicU8::new(0));
    let local = Rc::new(LocalEvent {
        flags: flags.clone(),
        waiter: Cell::new(None),
    });
    let mut registry = events.events.borrow_mut();
    let index = registry.insert(local.clone());
    let mut ready = events.ready.take();
    ready.reserve(registry.len());
    events.ready.set(ready);
    (
        RemoteEventSender(Arc::new(Senders {
            flags,
            wake: events.wake.clone(),
        })),
        RemoteEventReceiver {
            local,
            events: Rc::downgrade(events),
            index,
        },
    )
}

const NOTIFIED: u8 = 1;
const RECEIVER_CLOSED: u8 = 2;
const SENDERS_GONE: u8 = 4;

struct Senders {
    flags: Arc<AtomicU8>,
    wake: Arc<Wake>,
}

impl Senders {
    fn publish(&self, flag: u8) -> Result<(), ChannelError> {
        let previous = self.flags.fetch_or(flag, AcqRel);
        if previous & RECEIVER_CLOSED != 0 {
            return Err(ChannelError::Closed);
        }
        if previous & NOTIFIED == 0 {
            self.wake.signal();
        }
        Ok(())
    }
}

impl Drop for Senders {
    fn drop(&mut self) {
        let _ = self.publish(SENDERS_GONE);
    }
}

/// The cloneable, thread-safe sender of a [`remote_event`].
#[derive(Clone)]
pub struct RemoteEventSender(Arc<Senders>);

impl RemoteEventSender {
    /// Posts a notification without blocking or allocating.
    ///
    /// Multiple notifications can satisfy a single wait. Returns
    /// [`ChannelError::Closed`] if the receiver or its runtime has closed.
    pub fn notify(&self) -> Result<(), ChannelError> {
        self.0.publish(NOTIFIED)
    }

    /// Returns whether the receiver or its runtime has closed.
    pub fn is_closed(&self) -> bool {
        self.0.flags.load(Acquire) & RECEIVER_CLOSED != 0
    }
}

struct LocalEvent {
    flags: Arc<AtomicU8>,
    waiter: Cell<Option<Waker>>,
}

/// The runtime-local receiver of a [`remote_event`].
pub struct RemoteEventReceiver {
    local: Rc<LocalEvent>,
    events: std::rc::Weak<RemoteEvents>,
    index: Index,
}

impl RemoteEventReceiver {
    /// Consumes one pending notification or waits for the next one.
    ///
    /// Dropping a pending wait preserves the notification, even after a wake.
    /// After the last sender drops, a pending notification takes precedence
    /// over [`ChannelError::Closed`]. Runtime shutdown closes the receiver.
    pub async fn wait(&mut self) -> Result<(), ChannelError> {
        let event = &*self.local;
        let _clear = scopeguard::guard((), |_| drop(event.waiter.take()));
        poll_fn(|cx| {
            let flags = event.flags.fetch_and(!NOTIFIED, AcqRel);
            if flags & RECEIVER_CLOSED != 0 {
                Poll::Ready(Err(ChannelError::Closed))
            } else if flags & NOTIFIED != 0 {
                Poll::Ready(Ok(()))
            } else if flags & SENDERS_GONE != 0 {
                Poll::Ready(Err(ChannelError::Closed))
            } else {
                // Only this thread dispatches wakes, between task polls.
                event.waiter.set(Some(cx.waker().clone()));
                Poll::Pending
            }
        })
        .await
    }
}

impl Drop for RemoteEventReceiver {
    fn drop(&mut self) {
        self.local.flags.fetch_or(RECEIVER_CLOSED, Release);
        if let Some(events) = self.events.upgrade() {
            events.events.borrow_mut().remove(self.index);
        }
    }
}

// A single atomic orders publication against the decision to block. Either
// the runtime sees DIRTY before entering the kernel, or the sender sees
// SLEEPING and makes the descriptor readable. One write covers all events.
const BUSY: u8 = 0;
const SLEEPING: u8 = 1;
const DIRTY: u8 = 2;

struct Wake {
    state: AtomicU8,
    fd: Weak<OwnedFd>,
}

impl Wake {
    fn signal(&self) {
        if self.state.swap(DIRTY, AcqRel) == SLEEPING {
            // Pin the descriptor only for a write. Surviving senders must
            // neither keep a stopped runtime's fd open nor write to a reused fd.
            let Some(fd) = self.fd.upgrade() else {
                return;
            };
            loop {
                match rustix::io::write(&fd, &1_u64.to_ne_bytes()) {
                    Ok(_) | Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => continue,
                    Err(error) => panic!("remote event wake failed: {error}"),
                }
            }
        }
    }
}

// Ordinary user_data is an aligned Completion pointer or zero for a timeout.
pub(crate) const WAKE_TOKEN: u64 = 1;

pub(crate) struct RemoteEvents {
    wake: Arc<Wake>,
    fd: Arc<OwnedFd>,
    events: RefCell<HandleTable<Rc<LocalEvent>>>,
    armed: Cell<bool>,
    ready: Cell<Vec<Waker>>,
}

impl RemoteEvents {
    fn new() -> Self {
        let fd = Arc::new(
            eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
                .expect("cannot create remote event wakeup descriptor"),
        );
        Self {
            wake: Arc::new(Wake {
                state: AtomicU8::new(BUSY),
                fd: Arc::downgrade(&fd),
            }),
            fd,
            events: RefCell::new(HandleTable::new()),
            armed: Cell::new(false),
            ready: Cell::default(),
        }
    }

    pub(crate) fn prepare_sleep(
        &self,
        ring: &mut crate::task::Ring,
        stats: &crate::uring_stats::URingStats,
    ) -> bool {
        if self
            .wake
            .state
            .compare_exchange(BUSY, SLEEPING, AcqRel, Acquire)
            .is_err()
        {
            return false;
        }
        if !self.armed.replace(true) {
            let entry = opcode::PollAdd::new(types::Fd(self.fd.as_raw_fd()), libc::POLLIN as u32)
                .build()
                .user_data(WAKE_TOKEN);
            #[allow(clippy::useless_conversion)]
            ring.submit(&[entry.into()]);
            stats.increment_in_flight_io(1);
        }
        true
    }

    pub(crate) fn drain(&self) {
        self.armed.set(false);
        loop {
            match rustix::io::read(&self.fd, &mut [0; 8]) {
                Ok(_) | Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                Err(error) => panic!("remote event drain failed: {error}"),
            }
        }
    }

    // Withdraw sleep intent before running any wakers, including ordinary I/O.
    pub(crate) fn finish_enter(&self) -> bool {
        let state = &self.wake.state;
        state.load(Acquire) != BUSY && state.swap(BUSY, AcqRel) == DIRTY
    }

    pub(crate) fn dispatch(&self) {
        let mut ready = self.ready.take();
        ready.extend(self.events.borrow().iter().filter_map(|(_, event)| {
            if event.flags.load(Acquire) & (NOTIFIED | SENDERS_GONE) != 0 {
                event.waiter.take()
            } else {
                None
            }
        }));
        // Release the registry borrow before a waker can change registrations.
        for waker in ready.drain(..) {
            waker.wake();
        }
        self.ready.set(ready);
    }
}

impl Drop for RemoteEvents {
    fn drop(&mut self) {
        for (_, event) in self.events.get_mut().iter() {
            event.flags.fetch_or(RECEIVER_CLOSED, Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{configuration::BusyPoll, operations};
    use std::time::{Duration, Instant};

    static_assertions::assert_impl_all!(RemoteEventSender: Send, Sync, Clone);
    static_assertions::assert_not_impl_any!(RemoteEventReceiver: Send, Sync);

    #[crate::test]
    async fn notifications_coalesce_and_survive_cancel_after_wake() {
        let (tx, mut rx) = remote_event();
        let mut first = Box::pin(rx.wait());
        let mut registered = false;
        poll_fn(|cx| {
            if registered {
                return Poll::Ready(());
            }
            assert!(first.as_mut().poll(cx).is_pending());
            registered = true;
            tx.notify().unwrap();
            tx.clone().notify().unwrap();
            Poll::Pending
        })
        .await;
        drop(first);
        assert_eq!(rx.wait().await, Ok(()));
        let mut next = Box::pin(rx.wait());
        assert!(futures::poll!(&mut next).is_pending());
        drop(next);
        tx.notify().unwrap();
        drop(tx);
        assert_eq!(rx.wait().await, Ok(()));
        assert_eq!(rx.wait().await, Err(ChannelError::Closed));
    }

    #[crate::test]
    async fn closure_wakes_waiter_and_is_visible_to_clones() {
        let (tx, rx) = remote_event();
        let other = tx.clone();
        drop(rx);
        assert!(tx.is_closed());
        assert_eq!(other.notify(), Err(ChannelError::Closed));

        let (tx, mut rx) = remote_event();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            drop(tx);
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        assert_eq!(
            operations::timeout_at(deadline, rx.wait()).await,
            Ok(Err(ChannelError::Closed))
        );
        assert!(Instant::now() < deadline, "only the timeout woke the task");
        worker.join().unwrap();
    }

    #[test]
    fn runtime_shutdown_disconnects_handles_that_outlive_it() {
        let (tx, mut rx) = crate::run(0, async { remote_event() }).unwrap().unwrap();
        assert!(tx.is_closed());
        assert_eq!(tx.notify(), Err(ChannelError::Closed));
        crate::run(0, async move {
            assert_eq!(rx.wait().await, Err(ChannelError::Closed));
        })
        .unwrap()
        .unwrap();
    }

    #[test]
    fn busy_runtime_delivers_alongside_io() {
        crate::run_test_with_handle(
            "remote_busy",
            async |_| {
                let (a, mut first) = remote_event();
                let (b, mut second) = remote_event();
                let worker = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(5));
                    b.notify().unwrap();
                    a.notify().unwrap();
                });
                let (one, two, io) = futures::join!(first.wait(), second.wait(), operations::nop());
                one.unwrap();
                two.unwrap();
                io.unwrap();
                worker.join().unwrap();
            },
            false,
            BusyPoll::Always,
        );
    }

    #[crate::test]
    async fn concurrent_producers_wake_independent_tasks() {
        let mut tasks = Vec::new();
        let mut workers = Vec::new();
        let barrier = Arc::new(std::sync::Barrier::new(5));
        for _ in 0..4 {
            let (tx, mut rx) = remote_event();
            tasks.push(operations::spawn_task(async move { rx.wait().await }));
            let start = barrier.clone();
            workers.push(std::thread::spawn(move || {
                start.wait();
                tx.notify().unwrap();
            }));
        }
        operations::yield_io().await;
        barrier.wait();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[crate::test]
    async fn repeated_sleep_transitions_do_not_lose_notifications() {
        let (tx, mut rx) = remote_event();
        let (start, requests) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            for i in requests {
                if i % 32 == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                tx.notify().unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        operations::timeout_at(deadline, async {
            for i in 0..1024 {
                start.send(i).unwrap();
                rx.wait().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(Instant::now() < deadline, "only the timeout woke the task");
        drop(start);
        worker.join().unwrap();
    }
}
