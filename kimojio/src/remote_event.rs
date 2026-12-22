// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    num::{NonZeroU64, NonZeroUsize},
    os::fd::AsRawFd,
    rc::Rc,
    sync::{
        Arc, Weak,
        atomic::{
            AtomicU8, AtomicU64, AtomicUsize,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
        mpsc,
    },
    task::{Poll, Waker},
};

use rustix::event::{EventfdFlags, eventfd};
use rustix_uring::{opcode, types};

use crate::{
    ChannelError, Errno, HandleTable, Index, OwnedFd, UserData, task::TaskState, task_ref::TaskWake,
};

/// Creates a coalescing event on the current Kimojio runtime.
///
/// Send the sender to other threads. Keep the receiver on this runtime.
/// A notification means "check for work", not "one item arrived".
/// If you use the event with a queue, publish work before you notify and
/// drain the queue after each successful wait.
///
/// Sleeping receivers use ringless MSG_RING when available. On older kernels,
/// a Kimojio sender can submit MSG_RING on its active ring; other senders use
/// the receiver's shared eventfd without creating a runtime.
///
/// # Errors
///
/// Returns the OS error if the runtime cannot create its shared wakeup
/// descriptor. You can retry after freeing descriptors. Once initialized,
/// the runtime reuses the descriptor for all events and task wakers.
///
/// ```
/// use kimojio::operations;
///
/// kimojio::run(0, async {
///     let (sender, mut receiver) = operations::remote_event()?;
///     let worker = std::thread::spawn(move || sender.notify());
///     receiver.wait().await.unwrap();
///     worker.join().unwrap().unwrap();
///     Ok::<(), kimojio::Errno>(())
/// }).unwrap().unwrap().unwrap();
/// ```
pub fn remote_event() -> Result<(RemoteEventSender, RemoteEventReceiver), Errno> {
    let mut state = TaskState::get();
    let state = &mut *state;
    let events = RemoteEvents::get_or_init(&mut state.remote_events, &state.ring)?;
    let mut registry = events.registry.borrow_mut();
    let index = registry.slots.insert_fn(|index| Registration {
        shared: Arc::new(SharedEvent {
            flags: AtomicU8::new(0),
            lane: ((index.get() - 1) % LANES) as u8,
            senders: AtomicUsize::new(1),
            wake: events.wake.clone(),
        }),
        waiter: Cell::new(None),
    });
    if (index.get() - 1) / LANES == registry.blocks.len() {
        registry.blocks.push(Block::default());
    }
    let shared = &registry.slots.get(index).unwrap().shared;
    Ok((
        RemoteEventSender(shared.clone()),
        RemoteEventReceiver {
            shared: shared.clone(),
            events: Rc::downgrade(events),
            index,
        },
    ))
}

const NOTIFIED: u8 = 1;
const RECEIVER_CLOSED: u8 = 2;
const SENDERS_GONE: u8 = 4;

struct SharedEvent {
    flags: AtomicU8,
    lane: u8,
    senders: AtomicUsize,
    wake: Arc<Wake>,
}

impl SharedEvent {
    fn publish(&self, flag: u8) -> Result<(), ChannelError> {
        let previous = self.flags.fetch_or(flag, AcqRel);
        if previous & RECEIVER_CLOSED != 0 {
            return Err(ChannelError::Closed);
        }
        if previous & NOTIFIED == 0 {
            self.wake.signal(1 << self.lane);
        }
        Ok(())
    }
}

/// The cloneable, thread-safe sender of a [`remote_event`].
pub struct RemoteEventSender(Arc<SharedEvent>);

// The runtime also owns the event, but only sender handles keep the channel open.
impl Clone for RemoteEventSender {
    fn clone(&self) -> Self {
        let shared = self.0.clone();
        shared.senders.fetch_add(1, Relaxed);
        Self(shared)
    }
}

impl Drop for RemoteEventSender {
    fn drop(&mut self) {
        if self.0.senders.fetch_sub(1, AcqRel) == 1 {
            let _ = self.0.publish(SENDERS_GONE);
        }
    }
}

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

struct Registration {
    shared: Arc<SharedEvent>,
    waiter: Cell<Option<Waker>>,
}

// Each block maps LANES consecutive slots to the same wake bits. Only
// blocks with a pending wait participate in dispatch.
#[derive(Default)]
struct Block {
    waiting: u64,
    position: usize,
}

#[derive(Default)]
struct Registry {
    slots: HandleTable<Registration>,
    blocks: Vec<Block>,
    active: Vec<usize>,
    waiters: usize,
    ready: Vec<Waker>,
}

impl Registry {
    fn register(&mut self, index: Index, waker: Waker) -> Option<Waker> {
        let slot = self.slots.get(index).unwrap();
        if let Some(old) = slot.waiter.replace(Some(waker)) {
            return Some(old);
        }
        let id = (index.get() - 1) / LANES;
        let block = &mut self.blocks[id];
        if block.waiting == 0 {
            block.position = self.active.len();
            self.active.push(id);
        }
        block.waiting |= 1 << slot.shared.lane;
        self.waiters += 1;
        self.ready.reserve(self.waiters);
        None
    }

    fn unregister(&mut self, index: Index) -> Option<Waker> {
        let slot = self.slots.get(index).unwrap();
        let waker = slot.waiter.take()?;
        self.waiters -= 1;
        let block = &mut self.blocks[(index.get() - 1) / LANES];
        block.waiting &= !(1 << slot.shared.lane);
        if block.waiting == 0 {
            let pos = block.position;
            self.active.swap_remove(pos);
            if let Some(&moved) = self.active.get(pos) {
                self.blocks[moved].position = pos;
            }
        }
        Some(waker)
    }
}

/// The runtime-local receiver of a [`remote_event`].
pub struct RemoteEventReceiver {
    shared: Arc<SharedEvent>,
    events: std::rc::Weak<RemoteEvents>,
    index: Index,
}

impl RemoteEventReceiver {
    fn take_notification(&self) -> Poll<Result<(), ChannelError>> {
        let flags = self.shared.flags.load(Acquire);
        if flags & RECEIVER_CLOSED != 0 {
            Poll::Ready(Err(ChannelError::Closed))
        } else if flags & NOTIFIED != 0 {
            self.shared.flags.fetch_and(!NOTIFIED, AcqRel);
            Poll::Ready(Ok(()))
        } else if flags & SENDERS_GONE != 0 {
            Poll::Ready(Err(ChannelError::Closed))
        } else {
            Poll::Pending
        }
    }

    /// Consumes one pending notification or waits for the next one.
    ///
    /// Dropping a pending wait preserves the notification, even after a wake.
    /// After the last sender drops, a pending notification takes precedence
    /// over [`ChannelError::Closed`]. Runtime shutdown closes the receiver.
    pub async fn wait(&mut self) -> Result<(), ChannelError> {
        let mut registered = scopeguard::guard(false, |registered| {
            if registered && let Some(events) = self.events.upgrade() {
                let _old = events.registry.borrow_mut().unregister(self.index);
            }
        });
        poll_fn(|cx| {
            if let Poll::Ready(result) = self.take_notification() {
                return Poll::Ready(result);
            }
            let Some(events) = self.events.upgrade() else {
                return Poll::Ready(Err(ChannelError::Closed));
            };
            let waker = cx.waker().clone();
            let _old = events.registry.borrow_mut().register(self.index, waker);
            *registered = true;
            // A custom waker can re-enter the runtime during clone.
            self.take_notification()
        })
        .await
    }
}

impl Drop for RemoteEventReceiver {
    fn drop(&mut self) {
        self.shared.flags.fetch_or(RECEIVER_CLOSED, Release);
        if let Some(events) = self.events.upgrade() {
            let mut registry = events.registry.borrow_mut();
            // A forgotten wait can still be registered.
            let old = registry.unregister(self.index);
            registry.slots.remove(self.index);
            drop(registry);
            drop(old);
        }
    }
}

// A single atomic orders publication against the decision to block. Either
// the runtime sees a ready bit before entering the kernel, or the first
// sender sees SLEEPING alone and wakes the runtime.
const LANES: usize = 62;
const TASK_WAKE_BIT: u64 = 1 << LANES;
const BUSY: u64 = 0;
const SLEEPING: u64 = 1 << 63;

pub(crate) struct Wake {
    state: AtomicU64,
    target: Weak<WakeTarget>,
    tasks: mpsc::Sender<Arc<TaskWake>>,
}

impl Wake {
    pub(crate) fn enqueue(&self, task: Arc<TaskWake>) {
        if self.tasks.send(task).is_ok() {
            self.signal(TASK_WAKE_BIT);
        }
    }

    fn signal(&self, bits: u64) {
        if self.state.fetch_or(bits, AcqRel) == SLEEPING {
            // Pin the descriptor only while signaling, not for the sender's lifetime.
            if let Some(target) = self.target.upgrade() {
                target.signal();
            }
        }
    }
}

struct WakeTarget {
    ring: Option<RingWake>,
    event_fd: OwnedFd,
}

enum RingWake {
    Ringless(OwnedFd),
    Peer(Arc<OwnedFd>),
}

impl WakeTarget {
    fn new(ring: &crate::task::Ring) -> Result<Self, Errno> {
        let mut target = Self::eventfd_only()?;
        // The MSG_RING opcode probe doesn't tell us whether a sender without
        // its own ring can post a CQE. Send one harmless wake to find out.
        if let Ok(fd) = ring.duplicate_fd() {
            target.ring = Some(if send_msg_ring(&fd).is_ok() {
                RingWake::Ringless(fd)
            } else {
                RingWake::Peer(Arc::new(fd))
            });
        }
        Ok(target)
    }

    fn eventfd_only() -> Result<Self, Errno> {
        Ok(Self {
            ring: None,
            event_fd: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
        })
    }

    fn signal(&self) {
        // The runtime's probe can succeed even if the sender cannot use
        // MSG_RING. This sender owns the wake; later notifications coalesce.
        match &self.ring {
            Some(RingWake::Ringless(fd))
                if matches!(send_msg_ring(fd), Ok(()) | Err(Errno::OVERFLOW)) =>
            {
                return;
            }
            Some(RingWake::Peer(fd)) if crate::task::Ring::try_wake_peer(fd) => {
                #[cfg(test)]
                tests::CONFIRMED_PEER_WAKE.set(true);
                return;
            }
            _ => {}
        }
        eventfd_io(|| rustix::io::write(&self.event_fd, &1_u64.to_ne_bytes()))
            .expect("remote event wake failed");
    }
}

fn eventfd_io(mut operation: impl FnMut() -> Result<usize, Errno>) -> Result<(), Errno> {
    loop {
        match operation() {
            Ok(_) | Err(Errno::AGAIN) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error),
        }
    }
}

fn send_msg_ring(fd: &OwnedFd) -> Result<(), Errno> {
    let entry = opcode::MsgRingData::new(
        types::Fd(fd.as_raw_fd()),
        0,
        UserData::IncomingMessage.encode(),
        None,
    )
    .build();
    // SAFETY: This register operation requires -1, not a valid BorrowedFd.
    // The kernel copies one 64-byte SQE synchronously. It contains no pointers
    // and the target descriptor stays open until the call returns.
    let result = unsafe {
        libc::syscall(
            libc::SYS_io_uring_register,
            -1_i32,
            rustix::io_uring::IoringRegisterOp::RegisterSendMsgRing as u32,
            &entry,
            1_u32,
        )
    };
    if result < 0 {
        return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap());
    }
    Ok(())
}

pub(crate) struct RemoteEvents {
    pub(crate) wake: Arc<Wake>,
    target: Arc<WakeTarget>,
    registry: RefCell<Registry>,
    armed: Cell<bool>,
    tasks: mpsc::Receiver<Arc<TaskWake>>,
    batch: Cell<Vec<Arc<TaskWake>>>,
}

impl RemoteEvents {
    pub(crate) fn get_or_init<'a>(
        slot: &'a mut Option<Rc<Self>>,
        ring: &crate::task::Ring,
    ) -> Result<&'a Rc<Self>, Errno> {
        match slot {
            Some(events) => Ok(events),
            None => Ok(slot.insert(Rc::new(Self::new(WakeTarget::new(ring)?)))),
        }
    }

    fn new(target: WakeTarget) -> Self {
        let target = Arc::new(target);
        let (sender, tasks) = mpsc::channel();
        Self {
            wake: Arc::new(Wake {
                state: AtomicU64::new(BUSY),
                target: Arc::downgrade(&target),
                tasks: sender,
            }),
            target,
            registry: RefCell::new(Registry {
                active: Vec::with_capacity(1),
                ready: Vec::with_capacity(4),
                ..Registry::default()
            }),
            armed: Cell::new(false),
            tasks,
            batch: Cell::default(),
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
        // Keep the fallback armed across successful MSG_RING wakes.
        if !self.armed.replace(true) {
            let entry = opcode::PollAdd::new(
                types::Fd(self.target.event_fd.as_raw_fd()),
                libc::POLLIN as u32,
            )
            .build()
            .user_data(UserData::EventFd.encode());
            #[allow(clippy::useless_conversion)]
            ring.submit(&[entry.into()]);
            stats.increment_in_flight_io(1);
        }
        true
    }

    pub(crate) fn drain_eventfd(&self) {
        self.armed.set(false);
        eventfd_io(|| rustix::io::read(&self.target.event_fd, &mut [0; 8]))
            .expect("remote event drain failed");
    }

    #[cfg(feature = "virtual-clock")]
    pub(crate) fn has_pending(&self) -> bool {
        self.wake.state.load(Acquire) & !SLEEPING != 0
    }

    // Withdraw sleep intent before running any wakers, including ordinary I/O.
    pub(crate) fn finish_enter(&self) -> Option<NonZeroU64> {
        let state = &self.wake.state;
        if state.load(Acquire) == BUSY {
            return None;
        }
        NonZeroU64::new(state.swap(BUSY, AcqRel) & !SLEEPING)
    }

    pub(crate) fn dispatch(&self, dirty: NonZeroU64) {
        if dirty.get() & TASK_WAKE_BIT != 0 {
            // Keep each task marked queued until the batch is complete, so a
            // producer waking it continuously cannot starve local work.
            let mut batch = self.batch.take();
            batch.extend(self.tasks.try_iter());
            let mut state = TaskState::get();
            for task in batch.drain(..) {
                task.dispatch(&mut state);
            }
            self.batch.set(batch);
            if dirty.get() == TASK_WAKE_BIT {
                return;
            }
        }
        let mut registry = self.registry.borrow_mut();
        let mut ready = std::mem::take(&mut registry.ready);
        // Removing a block can move a later block into its position.
        for pos in (0..registry.active.len()).rev() {
            let id = registry.active[pos];
            let mut bits = registry.blocks[id].waiting & dirty.get();
            while bits != 0 {
                let offset = id * LANES + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let index = Index::from(NonZeroUsize::new(offset + 1).unwrap());
                // A wake bit can refer to a different block or a previous slot owner.
                let slot = registry.slots.get(index).unwrap();
                if slot.shared.flags.load(Acquire) & (NOTIFIED | SENDERS_GONE) != 0 {
                    ready.push(registry.unregister(index).unwrap());
                }
            }
        }
        // Release the registry borrow before a waker can change registrations.
        drop(registry);
        for waker in ready.drain(..) {
            waker.wake();
        }
        let mut registry = self.registry.borrow_mut();
        if ready.capacity() > registry.ready.capacity() {
            registry.ready = ready;
        }
    }
}

impl Drop for RemoteEvents {
    fn drop(&mut self) {
        for (_, slot) in self.registry.get_mut().slots.iter() {
            slot.shared.flags.fetch_or(RECEIVER_CLOSED, Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{configuration::BusyPoll, operations};
    use std::time::{Duration, Instant};

    thread_local! {
        pub(super) static CONFIRMED_PEER_WAKE: Cell<bool> = const { Cell::new(false) };
    }

    static_assertions::assert_impl_all!(RemoteEventSender: Send, Sync, Clone);
    static_assertions::assert_not_impl_any!(RemoteEventReceiver: Send, Sync);

    #[test]
    fn remote_event_retries_after_descriptor_exhaustion() {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

        const CHILD: &str = "KIMOJIO_REMOTE_EVENT_RLIMIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        // Create the rings first. Scheduling even the main task initializes
        // the shared wake descriptor, so exhaust descriptors before block_on.
        let mut runtime = crate::Runtime::new(0, crate::configuration::Configuration::new());
        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(0),
                ..limit
            },
        )
        .unwrap();
        let result = operations::remote_event();
        setrlimit(Resource::Nofile, limit).unwrap();
        assert_eq!(result.err(), Some(Errno::MFILE));

        let (sender, mut receiver) = operations::remote_event().unwrap();
        runtime
            .block_on(async move {
                let mut wait = std::pin::pin!(receiver.wait());
                assert!(futures::poll!(&mut wait).is_pending());
                let worker = std::thread::spawn(move || sender.notify());
                operations::timeout_at(Instant::now() + Duration::from_secs(5), wait)
                    .await
                    .unwrap()
                    .unwrap();
                worker.join().unwrap().unwrap();
            })
            .unwrap()
            .unwrap();
    }

    #[crate::test]
    async fn colliding_notifications_only_wake_their_own_waiters() {
        use std::task::{Context, Wake};

        #[derive(Default)]
        struct Counter(AtomicUsize);
        impl Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Relaxed);
            }
        }

        let (senders, mut receivers): (Vec<_>, Vec<_>) =
            (0..=2 * LANES).map(|_| remote_event().unwrap()).unzip();
        let mut waits = Vec::new();
        let mut counters = Vec::new();
        for rx in receivers.iter_mut().step_by(LANES) {
            let count = Arc::new(Counter::default());
            let waker = Waker::from(count.clone());
            let mut cx = Context::from_waker(&waker);
            let mut wait = Box::pin(rx.wait());
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            counters.push(count);
            waits.push(wait);
        }

        // Cancel the middle wait, moving the last block into its place.
        drop(waits.remove(1));
        senders[LANES].notify().unwrap();
        senders[2 * LANES].notify().unwrap();
        operations::yield_io().await;
        assert_eq!(counters[0].0.load(Relaxed), 0);
        assert_eq!(counters[1].0.load(Relaxed), 0);
        assert_eq!(counters[2].0.load(Relaxed), 1);
        waits.pop().unwrap().await.unwrap();
        senders[0].notify().unwrap();
        operations::yield_io().await;
        assert_eq!(counters[0].0.load(Relaxed), 1);
        drop(waits);
        receivers[LANES].wait().await.unwrap();
    }

    #[crate::test]
    async fn forgotten_wait_does_not_survive_slot_reuse() {
        let (old, mut rx) = remote_event().unwrap();
        let mut wait = Box::pin(rx.wait());
        assert!(futures::poll!(&mut wait).is_pending());
        std::mem::forget(wait);
        old.notify().unwrap();
        drop(rx);
        let (tx, mut rx) = remote_event().unwrap();
        assert_eq!(old.notify(), Err(ChannelError::Closed));
        let last = tx.clone();
        drop(tx);
        let mut wait = Box::pin(rx.wait());
        assert!(futures::poll!(&mut wait).is_pending());
        operations::yield_io().await;
        assert!(futures::poll!(&mut wait).is_pending());
        drop(last);
        assert_eq!(wait.await, Err(ChannelError::Closed));
    }

    #[crate::test]
    async fn notifications_coalesce_and_survive_cancel_after_wake() {
        let (tx, mut rx) = remote_event().unwrap();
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
        let (tx, rx) = remote_event().unwrap();
        let other = tx.clone();
        drop(rx);
        assert!(tx.is_closed());
        assert_eq!(other.notify(), Err(ChannelError::Closed));

        let (tx, mut rx) = remote_event().unwrap();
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
    fn abort_completes_task_parked_on_remote_event() {
        let configuration = crate::configuration::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        let outcome = crate::run_with_configuration(
            0,
            async {
                let (tx, mut rx) = remote_event().unwrap();
                let (started, ready) = futures::channel::oneshot::channel();
                let task = operations::spawn_task(async move {
                    started.send(()).unwrap();
                    rx.wait().await
                });
                ready.await.unwrap();
                task.abort();
                let outcome =
                    operations::timeout_at(Instant::now() + Duration::from_secs(1), task).await;
                drop(tx);
                outcome
            },
            configuration,
        )
        .unwrap()
        .unwrap();

        match outcome {
            Ok(Err(crate::TaskHandleError::Panic(payload))) => {
                assert_eq!(payload.downcast_ref::<&str>(), Some(&"Task aborted"));
            }
            other => panic!("expected an aborted task to join, got {other:?}"),
        }
    }

    #[test]
    fn abort_completes_task_with_nested_wait() {
        use futures::{StreamExt, stream::FuturesUnordered};

        let configuration = crate::configuration::Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        crate::run_with_configuration(
            0,
            async {
                let (tx, mut rx) = remote_event().unwrap();
                let task = operations::spawn_task(async move {
                    let mut waits = FuturesUnordered::new();
                    waits.push(rx.wait());
                    waits.next().await
                });
                operations::yield_io().await;
                task.abort();
                operations::yield_io().await;
                assert!(task.is_complete());
                assert!(tx.is_closed());
                let Err(crate::TaskHandleError::Panic(payload)) = task.await else {
                    panic!("expected an aborted task");
                };
                assert_eq!(payload.downcast_ref::<&str>(), Some(&"Task aborted"));
            },
            configuration,
        )
        .unwrap()
        .unwrap();
    }

    #[cfg(feature = "virtual-clock")]
    #[crate::test]
    async fn detached_result_drops_before_runtime_sleeps() {
        operations::virtual_clock_enable(true);
        operations::virtual_clock_set_idle_advance(|now, next| {
            next.map(|deadline| deadline.saturating_duration_since(now))
        });
        let start = operations::virtual_clock_now();
        let (tx, mut rx) = remote_event().unwrap();
        drop(operations::spawn_task(async move { tx }));
        assert_eq!(
            operations::timeout_at(start + Duration::from_secs(1), rx.wait()).await,
            Ok(Err(ChannelError::Closed))
        );
        assert_eq!(operations::virtual_clock_now(), start);
        operations::virtual_clock_enable(false);
    }

    #[test]
    fn runtime_shutdown_disconnects_handles_that_outlive_it() {
        let (tx, mut rx) = crate::run(0, async { remote_event().unwrap() })
            .unwrap()
            .unwrap();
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
                let (a, mut first) = remote_event().unwrap();
                let (b, mut second) = remote_event().unwrap();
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
            let (tx, mut rx) = remote_event().unwrap();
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
        check_sleep_transitions().await;
    }

    #[crate::test]
    async fn failed_msg_ring_wakes_via_eventfd() {
        // A valid descriptor that is not a ring makes the sender's syscall fail.
        let not_a_ring = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let target = WakeTarget {
            ring: Some(RingWake::Ringless(not_a_ring)),
            ..WakeTarget::eventfd_only().unwrap()
        };
        TaskState::get().remote_events = Some(Rc::new(RemoteEvents::new(target)));
        check_sleep_transitions().await;
    }

    #[crate::test]
    async fn eventfd_fallback_rearms_after_each_wake() {
        TaskState::get().remote_events = Some(Rc::new(RemoteEvents::new(
            WakeTarget::eventfd_only().unwrap(),
        )));
        check_sleep_transitions().await;
    }

    #[crate::test]
    async fn peer_opcode_and_external_eventfd_share_a_sleeping_receiver() {
        // Force the Linux 6.6 backend even when ringless register is available.
        if !TaskState::get()
            .probe
            .is_supported(opcode::MsgRingData::CODE)
        {
            return;
        }
        let destination = TaskState::get().ring.duplicate_fd().unwrap();
        TaskState::get().remote_events = Some(Rc::new(RemoteEvents::new(WakeTarget {
            ring: Some(RingWake::Peer(Arc::new(destination))),
            ..WakeTarget::eventfd_only().unwrap()
        })));
        let (peer, mut receiver) = remote_event().unwrap();
        let external = peer.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        let producer = std::thread::spawn(move || {
            crate::run(1, async move {
                operations::nop().await.unwrap();
                while peer.0.wake.state.load(Acquire) != SLEEPING {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
                let before = TaskState::get().stats.in_flight_io.get();
                peer.notify().unwrap();
                assert!(
                    CONFIRMED_PEER_WAKE.get(),
                    "used fallback instead of MSG_RING"
                );
                assert_eq!(before, TaskState::get().stats.in_flight_io.get());
            })
            .unwrap()
            .unwrap();
        });
        operations::timeout_at(deadline, receiver.wait())
            .await
            .unwrap()
            .unwrap();
        producer.join().unwrap();
        let producer = std::thread::spawn(move || {
            while external.0.wake.state.load(Acquire) != SLEEPING {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            drop(external);
        });
        assert_eq!(
            operations::timeout_at(deadline, receiver.wait()).await,
            Ok(Err(ChannelError::Closed))
        );
        producer.join().unwrap();
        assert!(Instant::now() < deadline);
    }

    #[crate::test]
    async fn busy_issuer_and_failed_peer_send_both_signal_eventfd_immediately() {
        operations::nop().await.unwrap();
        let not_a_ring = eventfd(0, EventfdFlags::CLOEXEC).unwrap();
        let target = WakeTarget {
            ring: Some(RingWake::Peer(Arc::new(not_a_ring))),
            ..WakeTarget::eventfd_only().unwrap()
        };
        let before = TaskState::get().stats.in_flight_io.get();
        {
            let _borrow = TaskState::get();
            target.signal();
        }
        target.signal();
        assert_eq!(TaskState::get().stats.in_flight_io.get(), before);
        let mut count = [0; 8];
        rustix::io::read(&target.event_fd, &mut count).unwrap();
        assert_eq!(u64::from_ne_bytes(count), 2);
    }

    async fn check_sleep_transitions() {
        let (tx, mut rx) = remote_event().unwrap();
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
