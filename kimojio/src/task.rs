// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! Task represents the per-task state. A Task is bound to a thread. Tasks can
//! suspend and be woken up by I/O. There can be many pending futures per task.
//!
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    mem::swap,
    os::fd::AsRawFd,
    panic::AssertUnwindSafe,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    thread::ThreadId,
};

#[cfg(feature = "io_uring_cmd")]
use rustix_uring::{cqueue::Entry32 as CQE, squeue::Entry128 as SQE};

#[cfg(not(feature = "io_uring_cmd"))]
use rustix_uring::{cqueue::Entry as CQE, squeue::Entry as SQE};

mod lifecycle;
use lifecycle::TaskLifecycle;

type IoUring = rustix_uring::IoUring<SQE, CQE>;

use crate::{
    Completion, EAGAIN, EBUSY, EINTR, HandleTable, Index, UserData,
    async_event::{WaitData, WaitList},
    mut_in_place_cell::MutInPlaceCell,
    task_ref::LocalWake,
    task_state_cell::{TaskStateCell, TaskStateCellRef},
    tracing::{EventEnvelope, Events},
    uring_stats::URingStats,
};

/// This is the maximum number of submission entries that can be
/// enqueued before we have to flush them to the kernel.
pub const IO_URING_SUBMISSION_ENTRIES: usize = 128;

/// The maximum number of completion pool entries that can be pooled for re-use.
pub const MAX_COMPLETION_POOL_ENTRIES: usize = 4096;

/// How the scheduler should treat a task. A wake or abort can change this
/// state before the current poll returns.
#[derive(Copy, Clone, Debug, PartialEq)]
#[repr(u8)]
pub enum TaskReadyState {
    Unknown = 0,
    /// Queued for a poll, possibly by a self-wake.
    Ready = 1,
    /// Dequeued for the current poll.
    Running = 2,
    /// Waiting for a wake with no queue entry.
    Suspend = 3,
    /// Cancellation requested but not yet processed.
    Aborted = 4,
    /// Never poll again, even if a stale queue entry remains.
    Complete = 5,
}

/// `FutureOrResult` exists to have a single allocation and a single dyn for any kind
/// of future that can be wrapped in a task.
pub trait FutureOrResult {
    /// Poll the future. When the future is ready, this will return `Poll::Ready(())`,
    /// and the `result` call can be used to discover the result.
    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context) -> std::task::Poll<()>;

    /// Returns `None` if the task is still pending or the caller already took the result.
    /// On success, writes the output to `value` and returns `Some(Ok(()))`.
    /// On panic or abort, returns `Some(Err(payload))` without touching `value`.
    ///
    /// # Safety
    ///
    /// If the task can return `Ok`, `value` must point to writable, correctly
    /// aligned storage for the task's output type.
    unsafe fn result(
        self: Pin<&mut Self>,
        value: *mut (),
    ) -> Option<Result<(), Box<dyn std::any::Any + Send + 'static>>>;
}

pin_project_lite::pin_project! {
    /// `TaskFuture` is either a future that is being polled, or a result
    /// returned by that future, or a panic result from polling the future.
    #[project = TaskFutureProj]
    #[project_replace = TaskFutureProjReplace]
    pub enum TaskFuture<F> where F: Future {
        Future {
            #[pin]
            future: F,
        },
        Result {
            result: Option<Result<F::Output, Box<dyn std::any::Any + Send + 'static>>>,
        }
    }
}

impl<F: Future> FutureOrResult for TaskFuture<F> {
    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context) -> std::task::Poll<()> {
        let this = self.as_mut().project();
        match this {
            TaskFutureProj::Future { future } => {
                // SAFETY: if the future panics, we will drop it when we replace TaskFuture::Future
                // with TaskFuture::Result. That ensures the future will not get repolled. There is
                // still the possibility that panic unsafe code in the future has left state in
                // an invalid state that was shared with this future, for example with Rc.
                match std::panic::catch_unwind(AssertUnwindSafe(move || {
                    // the actual poll
                    future.poll(cx)
                })) {
                    Ok(std::task::Poll::Ready(result)) => {
                        self.project_replace(TaskFuture::Result {
                            result: Some(Ok(result)),
                        });
                        std::task::Poll::Ready(())
                    }
                    Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                    Err(panic_value) => {
                        self.project_replace(TaskFuture::Result {
                            result: Some(Err(panic_value)),
                        });
                        std::task::Poll::Ready(())
                    }
                }
            }
            TaskFutureProj::Result { result: _ } => panic!("No future while in non-terminal state"),
        }
    }

    unsafe fn result(
        mut self: Pin<&mut Self>,
        out_value: *mut (),
    ) -> Option<Result<(), Box<dyn std::any::Any + Send + 'static>>> {
        let this = self.as_mut().project();
        match this {
            TaskFutureProj::Future { future: _ } => None,
            TaskFutureProj::Result { result } => match result.take() {
                Some(Ok(value)) => {
                    let out_value = out_value as *mut F::Output;
                    unsafe {
                        out_value.write(value);
                    }
                    Some(Ok(()))
                }
                Some(Err(e)) => Some(Err(e)),
                None => None,
            },
        }
    }
}

pub struct Task {
    // The activity_id associated with this task, for tracing.
    pub activity_id: Cell<uuid::Uuid>,

    // The tenant_id associated with this task, for tracing.
    pub tenant_id: Cell<uuid::Uuid>,

    pub(crate) lifecycle: TaskLifecycle,

    // The identifier of this task.
    pub task_index: Index,
    pub(crate) wake: RefCell<Option<LocalWake>>,

    // If a task is high priority and wakes up another task, that task will
    // inherit the high priority and will be scheduled immediately, without
    // necessarily wait for I/O to be submitted.
    pub high_priority: Cell<bool>,

    pub tag: Cell<u32>,

    // A list of tasks that are suspended and would like to
    // be made ready when this task goes to Complete ready state.
    pub joining_tasks: WaitList,

    io_scope_completions: MutInPlaceCell<Option<IoScopeCompletions>>,

    // The task state from which this task originates
    pub task_state: *const TaskState,
}

#[derive(Default)]
pub(crate) struct IoScopeCompletions {
    pub completions: Vec<Rc<Completion>>,
    pub waits: Vec<Rc<WaitData>>,
    // Dropping the batch cancels outstanding cross-runtime calls.
    calls: Vec<futures::channel::oneshot::Sender<()>>,
}

impl Task {
    pub(crate) fn will_wake(&self, waker: &std::task::Waker) -> bool {
        self.wake
            .borrow()
            .as_ref()
            .is_some_and(|wake| wake.waker.will_wake(waker))
    }

    pub(crate) fn replace_io_scope_completions(
        &self,
        mut new_completions: Option<IoScopeCompletions>,
    ) -> Option<IoScopeCompletions> {
        self.io_scope_completions.use_mut(|io_scope_completions| {
            std::mem::swap(io_scope_completions, &mut new_completions)
        });
        new_completions
    }

    pub(crate) fn register_io(&self, completion: &Rc<Completion>) {
        self.io_scope_completions.use_mut(|io_scope_completions| {
            if let Some(io_scope_completions) = io_scope_completions {
                io_scope_completions.completions.push(completion.clone());
            }
        })
    }

    pub(crate) fn cancel_io_scope_completions(&self, mut task_state: TaskStateCellRef<'_>) {
        // Completion and wake callbacks can register more work or cancel this scope again.
        let batch = self.io_scope_completions.use_mut(|scope| {
            std::mem::take(
                scope
                    .as_mut()
                    .expect("must be called from an io_scope callback"),
            )
        });
        for completion in batch.completions {
            completion.cancel(&mut task_state);
            task_state.return_completion(completion);
        }
        // flush the added SQE
        task_state = crate::runtime::submit_and_complete_io_all(task_state, true);

        for wait in batch.waits {
            wait.canceled.set(true);
            task_state = wait.wake(task_state);
        }
        // Dropping a sender can invoke a custom waker.
        drop(task_state);
        drop(batch.calls);
    }

    pub(crate) fn register_wait(&self, wait: &Rc<WaitData>) {
        self.io_scope_completions.use_mut(|io_scope_completions| {
            // A wait may move between scopes. Its cached slot is only a hint.
            if let Some(scope) = io_scope_completions
                && !scope
                    .waits
                    .get(wait.scope_slot.get())
                    .is_some_and(|registered| Rc::ptr_eq(registered, wait))
            {
                wait.scope_slot.set(scope.waits.len());
                scope.waits.push(wait.clone());
            }
        })
    }

    fn new<F>(
        future: F,
        wake: LocalWake,
        task_state: *const TaskState,
        activity_id: uuid::Uuid,
        tenant_id: uuid::Uuid,
    ) -> Rc<Self>
    where
        F: Future + 'static,
    {
        Rc::new(Task {
            activity_id: Cell::new(activity_id),
            tenant_id: Cell::new(tenant_id),
            lifecycle: TaskLifecycle::new(future),
            joining_tasks: WaitList::new(),
            task_index: wake.index(),
            wake: RefCell::new(Some(wake)),
            high_priority: Cell::new(false),
            // start at 1 as zero is reserved for RingEnter start/end
            tag: Cell::new(1),
            io_scope_completions: MutInPlaceCell::new(None),
            task_state,
        })
    }
}

#[derive(Default)]
pub(crate) struct TraceBuffer {
    // A trace buffer for this thread
    pub trace_configuration: Option<Box<dyn crate::TraceConfiguration>>,
    // A thread id that is a zero based index
    pub thread_idx: u8,
}

impl TraceBuffer {
    #[inline(always)]
    pub fn write_event(&self, task_index: Option<Index>, event: Events) {
        if let Some(buffer) = &self.trace_configuration {
            buffer.trace(EventEnvelope {
                thread_index: self.thread_idx,
                task_index,
                event,
            });
        }
    }
}

pub struct Ring {
    inner: IoUring,
    // Keep an unconfirmed SQE's descriptor valid even after eventfd fallback.
    wake_destination: Option<Arc<crate::OwnedFd>>,
    // A racing unrelated completion must still reach normal dispatch.
    saved_cqe: Option<CQE>,
}

#[derive(Clone, Copy)]
enum WakeIssuer {
    External,
    EventFd,
    MsgRing,
}

thread_local! {
    static WAKE_ISSUER: Cell<WakeIssuer> = const { Cell::new(WakeIssuer::External) };
}

impl Ring {
    pub(crate) fn duplicate_fd(&self) -> Result<crate::OwnedFd, crate::Errno> {
        rustix::io::fcntl_dupfd_cloexec(&self.inner, 0)
    }

    pub fn new(iopoll: bool) -> Self {
        let mut ring_builder = rustix_uring::IoUring::builder();
        if cfg!(feature = "setup_single_issuer") {
            // setup_single_issuer() accepts &mut self, no need to rebind
            // ring_builder to the return value from setup_single_issuer()
            ring_builder.setup_single_issuer();
        }
        if iopoll {
            ring_builder.setup_iopoll();
        }
        let entries = IO_URING_SUBMISSION_ENTRIES as u32;
        Self {
            inner: ring_builder.build(entries).unwrap(),
            wake_destination: None,
            saved_cqe: None,
        }
    }

    /// Try exactly one non-waiting submission on an already running runtime.
    /// Without a confirmed sender CQE, the caller must also signal eventfd.
    pub(crate) fn try_wake_peer(destination: &Arc<crate::OwnedFd>) -> bool {
        // Never initialize TASK_STATE on an external sender thread.
        if !matches!(WAKE_ISSUER.get(), WakeIssuer::MsgRing) {
            return false;
        }
        TaskState::try_with_mut(|state| state.ring.send_peer_wake(destination, &state.stats))
            .unwrap_or(false)
    }

    fn send_peer_wake(&mut self, destination: &Arc<crate::OwnedFd>, stats: &URingStats) -> bool {
        // Don't flush a task's batch or reap unrelated I/O to make room.
        if self.wake_destination.is_some()
            || !self.inner.submission().is_empty()
            || !self.inner.completion().is_empty()
        {
            return false;
        }
        let sqe = rustix_uring::opcode::MsgRingData::new(
            rustix_uring::types::Fd(destination.as_raw_fd()),
            0,
            UserData::IncomingMessage.encode(),
            None,
        )
        .build()
        .user_data(UserData::OutgoingMessage.encode());
        // SAFETY: no pointers; the ring pins the target until the source CQE.
        #[allow(clippy::useless_conversion)]
        if unsafe { self.inner.submission().push(&sqe.into()) }.is_err() {
            return false;
        }
        self.wake_destination = Some(destination.clone());
        stats.increment_in_flight_io(1);
        if self.inner.submit() != Ok(1) {
            return false;
        }
        match self.inner.completion().next() {
            Some(cqe) if UserData::is_outgoing_message(cqe.user_data()) => {
                self.wake_destination = None;
                stats.decrement_in_flight_io(1);
                cqe.result().is_ok()
            }
            other => {
                self.saved_cqe = other;
                false
            }
        }
    }

    /// Blocks if want > 0. want is the number of CQEs to wait for.
    /// Returns the number of SQEs submitted.
    pub fn submit_and_wait(&self, want: usize) -> usize {
        match self.inner.submitter().submit_and_wait(want) {
            Ok(submitted) => submitted,
            Err(e) => match e.raw_os_error() {
                EAGAIN | EBUSY | EINTR => {
                    // EAGAIN indicates temporary inability to allocate resources.
                    // EBUSY means no CQE positions available
                    // EINTR means we got as signal
                    // In these three cases, the guidance is to process completions and continue
                    0
                }
                _ => {
                    // EBADF, EFAULT, EINVAL, ENXIO, EOPNOTSUPP
                    panic!("Error submitting or waiting for IO: {e:?}");
                }
            },
        }
    }

    pub fn should_enter(&mut self, want: usize) -> bool {
        if want > 0 || self.inner.params().is_setup_iopoll() {
            return true;
        }

        let submission = self.inner.submission();
        !submission.is_empty() || submission.cq_overflow()
    }

    pub fn register_probe(&self) -> rustix_uring::Probe {
        let mut probe = rustix_uring::Probe::new();
        self.inner.submitter().register_probe(&mut probe).unwrap();
        probe
    }

    pub fn get_completion_count(&mut self) -> usize {
        self.inner.completion().len() + usize::from(self.saved_cqe.is_some())
    }

    pub(crate) fn has_saved_completion(&self) -> bool {
        self.saved_cqe.is_some()
    }

    #[inline(always)]
    pub fn get_next_cqe(&mut self) -> Option<CQE> {
        self.saved_cqe
            .take()
            .or_else(|| self.inner.completion().next())
    }

    #[inline(always)]
    pub(crate) fn submit(&mut self, entries: &[SQE]) {
        // SAFETY: Only runtime code submits entries. It keeps referenced
        // buffers alive and uses UserData::encode for each single-shot SQE.
        let result = unsafe { self.inner.submission().push_multiple(entries) };
        if result.is_err() {
            self.submit_and_wait(0);
            unsafe { self.inner.submission().push_multiple(entries) }.expect("Can not push SQE");
        }
    }
}

use enter_stats::EnterStats;

#[cfg(all(not(test), not(feature = "enter_stats")))]
mod enter_stats {
    #[derive(Default)]
    pub struct EnterStats;

    impl EnterStats {
        pub fn new() -> Self {
            Self
        }

        pub fn start(&mut self) {}
        pub fn stop(&mut self) {}
        pub fn report(&self, _msg: &str) {}
    }
}

#[cfg(any(test, feature = "enter_stats"))]
mod enter_stats {
    use crate::timer::Timer;

    pub struct EnterStats {
        pub sum: u64,
        pub count: u64,
        pub min: u64,
        pub max: u64,
        pub start: u64,
    }

    impl EnterStats {
        pub fn new() -> Self {
            Self {
                sum: 0,
                count: 0,
                min: u64::MAX,
                max: 0,
                start: 0,
            }
        }
        pub fn start(&mut self) {
            self.start = Timer::ticks();
        }
        pub fn stop(&mut self) {
            let elapsed = Timer::ticks() - self.start;
            self.sum += elapsed;
            self.count += 1;
            self.min = std::cmp::min(self.min, elapsed);
            self.max = std::cmp::max(self.max, elapsed);
        }
        pub fn report(&self, msg: &str) {
            let t_per_us = Timer::ticks_per_us();
            if self.count > 0 {
                println!(
                    "EnterStats {msg}  count: {} , sum: {}ns, avg: {}ns, min: {}ns, max: {}ns",
                    self.count,
                    1000 * self.sum / t_per_us,
                    1000 * self.sum / t_per_us * self.count,
                    1000 * self.min / t_per_us,
                    1000 * self.max / t_per_us
                )
            } else {
                println!("EnterStats {msg}  count: 0",);
            }
        }
    }

    impl Default for EnterStats {
        fn default() -> Self {
            Self::new()
        }
    }
}

// All the information about tasks and task readiness
pub struct TaskState {
    // The current number of tasks that exist for this thread.
    // When it goes to zero, the thread can exit.
    pub task_count: usize,

    // true if the last task to be polled was a cpu task. Used
    // to determine whether or not to submit I/O early.
    pub last_ready_cpu: bool,

    // The thread id of the thread
    pub thread_id: ThreadId,

    // The I/O URing for this thread
    pub ring: Ring,

    // The I/O URing for this thread (with IO Poll enabled)
    pub ring_poll: Ring,

    pub(crate) trace_buffer: TraceBuffer,

    // Statistics for this thread (TODO replace with trace buffer analysis)
    pub stats: URingStats,

    // sum, count, min, max of duration of enter calls without wait
    pub enter_stats: EnterStats,

    // sum, count, min, max of duration of enter calls with wait
    pub enter_stats_wait: EnterStats,

    // The task that is in Running state
    pub current_task: Option<Rc<Task>>,

    // A list of Ready tasks that would like to run with I/O priority.
    // Tasks that become ready are added here, and then moved to
    // ready_task_list_io as a cohort.
    pub fill_ready_task_list_io: VecDeque<Rc<Task>>,

    // A list of Ready tasks to be polled together before the next
    // I/O uring submission.
    pub ready_task_list_io: VecDeque<Rc<Task>>,

    // A list of Ready tasks that would like to run with CPU priority
    pub ready_task_list_cpu: VecDeque<Rc<Task>>,

    pub(crate) remote_events: Option<Rc<crate::remote_event::RemoteEvents>>,

    pub(crate) completion_pool: VecDeque<Rc<Completion>>,

    // All tasks
    pub tasks: HandleTable<Rc<Task>>,
    spare_wakes: Vec<LocalWake>,

    pub completed_tasks: VecDeque<Rc<Task>>,

    // An id for tracking begin and end trace events. It does not guarantee
    // uniqueness but relies on wrap around taking enough time.
    pub next_tag: u32,

    // probe is used to check if the kernel supports certain I/O uring operations
    pub probe: rustix_uring::Probe,

    // Boolean indicating if the event loop should continue to process new
    // events or immediately terminate. Used internally to implement shutdown
    // at the application.rs framework level.
    pub keep_running: bool,

    #[cfg(feature = "fault_injection")]
    pub fault: Option<(usize, rustix_uring::Errno)>,

    #[cfg(feature = "virtual-clock")]
    pub(crate) clock: Option<crate::virtual_clock::VirtualClockState>,
    // Two clocks can have the same epoch if created within one system clock tick.
    #[cfg(feature = "virtual-clock")]
    pub(crate) clock_generation: u64,
}

thread_local! {
    static TASK_STATE: TaskStateCell = TaskStateCell::new(TaskState::default());
}

impl TaskState {
    pub fn new() -> Self {
        let ring = Ring::new(false);
        let ring_poll = Ring::new(true);
        let probe = ring.register_probe();
        Self {
            task_count: 0,
            last_ready_cpu: false,
            thread_id: std::thread::current().id(),
            ring,
            ring_poll,
            trace_buffer: TraceBuffer::default(),
            stats: URingStats::new(),
            enter_stats: EnterStats::new(),
            enter_stats_wait: EnterStats::new(),
            current_task: None,
            fill_ready_task_list_io: VecDeque::new(),
            ready_task_list_io: VecDeque::new(),
            ready_task_list_cpu: VecDeque::new(),
            remote_events: None,
            completion_pool: VecDeque::new(),
            tasks: HandleTable::new(),
            spare_wakes: Vec::new(),
            completed_tasks: VecDeque::new(),
            probe,
            keep_running: true,
            next_tag: 0,
            #[cfg(feature = "fault_injection")]
            fault: None,
            #[cfg(feature = "virtual-clock")]
            clock: None,
            #[cfg(feature = "virtual-clock")]
            clock_generation: 0,
        }
    }

    #[cfg(feature = "fault_injection")]
    pub fn inject_fault(&mut self, operation: usize, fault: rustix_uring::Errno) {
        self.fault = Some((operation, fault));
    }

    #[inline(always)]
    pub fn get() -> TaskStateCellRef<'static> {
        let task_state = TASK_STATE.with(|task_state| task_state as *const TaskStateCell);
        // SAFETY: although thread locals are not actually static, we can
        // treat this one as if it might as well be, since tasks can not
        // run after their thread is gone.
        let task_state = unsafe { &*task_state };
        task_state.borrow_mut()
    }

    pub(crate) fn try_with_mut<T>(f: impl FnOnce(&mut Self) -> T) -> Option<T> {
        TASK_STATE
            .try_with(|cell| cell.try_borrow_mut().map(|mut state| f(&mut state)))
            .ok()
            .flatten()
    }

    #[inline(always)]
    pub fn get_task_count(&self) -> usize {
        self.task_count
    }

    /// Only runtime threads with MSG_RING support may issue peer wakes.
    pub(crate) fn install_wake_issuer(&self) -> impl Drop + use<> {
        let supported = self
            .probe
            .is_supported(rustix_uring::opcode::MsgRingData::CODE);
        let issuer = if supported {
            WakeIssuer::MsgRing
        } else {
            WakeIssuer::EventFd
        };
        scopeguard::guard(WAKE_ISSUER.replace(issuer), |previous| {
            WAKE_ISSUER.set(previous)
        })
    }

    pub(crate) fn register_scoped_call() -> Option<futures::channel::oneshot::Receiver<()>> {
        // A client can run on a foreign executor. Do not create rings there.
        if matches!(WAKE_ISSUER.get(), WakeIssuer::External) {
            return None;
        }
        let task = Self::get().current_task.clone()?;
        task.io_scope_completions.use_mut(|scope| {
            let scope = scope.as_mut()?;
            let (cancel, canceled) = futures::channel::oneshot::channel();
            scope.calls.push(cancel);
            Some(canceled)
        })
    }

    pub(crate) fn complete_peer_send(&mut self) {
        // A send reaped here already used the fallback, irrespective of result.
        self.ring.wake_destination = None;
    }

    #[inline(always)]
    pub fn get_completion_count(&mut self, iopoll: bool) -> usize {
        if iopoll {
            self.ring_poll.get_completion_count()
        } else {
            self.ring.get_completion_count()
        }
    }

    #[inline(always)]
    pub fn get_next_cqe(&mut self, iopoll: bool) -> Option<CQE> {
        if iopoll {
            self.ring_poll.get_next_cqe()
        } else {
            self.ring.get_next_cqe()
        }
    }

    #[inline(always)]
    pub fn get_current_task(&self) -> Rc<Task> {
        self.current_task.as_ref().unwrap().clone()
    }

    #[inline(always)]
    pub fn get_current_thread_id(&self) -> std::thread::ThreadId {
        self.thread_id
    }

    #[inline(always)]
    pub fn get_next_tag(&mut self) -> u32 {
        let next_tag = self.next_tag;
        self.next_tag = u32::wrapping_add(next_tag, 1);
        next_tag
    }

    #[inline(always)]
    pub fn get_current_activity_id(&self) -> uuid::Uuid {
        self.current_task
            .as_ref()
            .map(|task| task.activity_id.get())
            .unwrap_or_default()
    }

    #[inline(always)]
    pub fn get_current_tenant_id(&self) -> uuid::Uuid {
        self.current_task
            .as_ref()
            .map(|task| task.tenant_id.get())
            .unwrap_or_default()
    }

    pub fn set_current_activity_id_and_tenant_id(
        &mut self,
        activity_id: uuid::Uuid,
        tenant_id: uuid::Uuid,
    ) {
        if let Some(current_task) = self.current_task.as_ref() {
            current_task.activity_id.set(activity_id);
            current_task.tenant_id.set(tenant_id);
        }
    }

    pub fn any_ready(&self) -> bool {
        !self.fill_ready_task_list_io.is_empty()
            | !self.ready_task_list_io.is_empty()
            | !self.ready_task_list_cpu.is_empty()
    }

    #[cfg(feature = "virtual-clock")]
    pub(crate) fn is_idle(&self) -> bool {
        !self.any_ready()
            && !self
                .remote_events
                .as_ref()
                .is_some_and(|events| events.has_pending())
    }

    /// Trigger a shutdown of the uringruntime instance actively running on
    /// this thread. Internally, the processing loop will exit after finishing
    /// the current iteration. Other pending completions and tasks may continue
    /// executing until the next iteration around the event loop. After this
    /// method is called, the event loop will terminate and kimojio::run()
    /// will return back to the calling thread.
    pub(crate) fn shutdown(&mut self) {
        self.keep_running = false
    }

    pub(crate) fn schedule_new<F>(
        &mut self,
        future: F,
        activity_id: uuid::Uuid,
        tenant_id: uuid::Uuid,
    ) -> Rc<Task>
    where
        F: Future + 'static,
    {
        let task_state_ptr = self as *const TaskState;
        let task_index = self.tasks.insert_fn(|task_index| {
            // HandleTable reuses the most recently freed slot first.
            let wake = self
                .spare_wakes
                .pop_if(|wake| wake.index() == task_index)
                .unwrap_or_else(|| {
                    let events = crate::remote_event::RemoteEvents::get_or_init(
                        &mut self.remote_events,
                        &self.ring,
                    )
                    .expect("cannot create task wakeup descriptor");
                    LocalWake::new(task_index, self.thread_id, &events.wake)
                });
            Task::new(future, wake, task_state_ptr, activity_id, tenant_id)
        });
        let task = self.tasks.get(task_index).unwrap().clone(); // just added
        self.task_count += 1;
        self.schedule_io_internal(task.clone());

        task
    }

    fn schedule_io_internal(&mut self, task: Rc<Task>) {
        assert_eq!(
            self as *const TaskState, task.task_state,
            "It is incorrect to wake a uringruntime task from another thread"
        );

        let tag = self.get_next_tag();
        let activity_id = task.activity_id.get();
        let tenant_id = task.tenant_id.get();
        task.tag.set(tag);
        self.write_event(
            task.task_index,
            Events::TaskScheduled {
                tag,
                activity_id,
                tenant_id,
                io: true,
            },
        );

        let high_priority = self
            .current_task
            .as_ref()
            .is_some_and(|task| task.high_priority.get());
        if high_priority {
            self.ready_task_list_io.push_back(task);
        } else {
            self.fill_ready_task_list_io.push_back(task);
        }
    }

    pub fn schedule_io(&mut self, task: Rc<Task>) {
        if task.lifecycle.schedule() {
            self.schedule_io_internal(task);
        }
    }

    pub fn schedule_cpu(&mut self, task: Rc<Task>) {
        if task.lifecycle.schedule() {
            self.ready_task_list_cpu.push_back(task);
        }
    }

    pub fn complete_task<'a>(cell: &'a TaskStateCell, task: &Task) -> TaskStateCellRef<'a> {
        task.lifecycle.finish();
        task.joining_tasks.wake_all();

        // borrow after updating task state and especially invoking wakers,
        // as this may recursively need to borrow TaskStateCellRef.
        let mut this = cell.borrow_mut();
        if let Some(task) = this.tasks.remove(task.task_index)
            && let Some(wake) = task.wake.take()
            && wake.can_reuse()
        {
            this.spare_wakes.push(wake);
        }
        this.task_count -= 1;
        this
    }

    pub fn prepare_cohort(&mut self) {
        if self.ready_task_list_io.is_empty() {
            swap(
                &mut self.ready_task_list_io,
                &mut self.fill_ready_task_list_io,
            )
        } else {
            // old cohort still leftover due to submission queue being full,
            // just continue working on the old one.
        }
    }

    pub fn get_ready(&mut self) -> Option<Rc<Task>> {
        if let Some(task) = self.ready_task_list_io.pop_front() {
            self.stats.increment_tasks_polled_io();
            task.lifecycle.start_running();
            self.last_ready_cpu = false;
            return Some(task);
        }

        if self.last_ready_cpu {
            self.last_ready_cpu = false;
            return None;
        }

        if let Some(task) = self.ready_task_list_cpu.pop_front() {
            task.lifecycle.start_running();
            self.stats.increment_tasks_polled_cpu();
            self.last_ready_cpu = true;
            Some(task)
        } else {
            self.last_ready_cpu = false;
            None
        }
    }

    #[inline(always)]
    pub fn write_event(&self, task_index: Index, event: Events) {
        self.trace_buffer.write_event(Some(task_index), event)
    }

    pub fn abort_task(&mut self, task: Rc<Task>) {
        if task.lifecycle.abort() {
            self.schedule_io_internal(task);
        }
    }

    pub(crate) fn return_completion(&mut self, completion: Rc<Completion>) {
        debug_assert!(
            Rc::weak_count(&completion) == 0,
            "Completion should not have weak refs"
        );
        if self.completion_pool.len() < MAX_COMPLETION_POOL_ENTRIES
            // Since we do not use weak refs for completions, a strong count of 1
            // on our owned Rc<> indicates that we are the only owner of the completion.
            && Rc::strong_count(&completion) == 1
        {
            self.completion_pool.push_back(completion)
        }
    }

    pub(crate) fn new_completion(&mut self, completion: Completion) -> Rc<Completion> {
        if let Some(mut existing) = self.completion_pool.pop_front() {
            let ptr =
                Rc::get_mut(&mut existing).expect("Pooled completion must have singular refcount");
            *ptr = completion;
            existing
        } else {
            Rc::new(completion)
        }
    }
}

impl Default for TaskState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_event_failed_enter_pins_destination_until_retry_completes() {
        let cell = TaskStateCell::new(TaskState::new());
        let mut state = cell.borrow_mut();
        if !state
            .probe
            .is_supported(rustix_uring::opcode::MsgRingData::CODE)
        {
            return;
        }
        state.ring.inner = IoUring::builder().setup_r_disabled().build(8).unwrap();
        let mut target = Ring::new(false);
        let destination = Arc::new(target.duplicate_fd().unwrap());
        let pin = Arc::downgrade(&destination);
        // The SQE is queued but enter cannot submit it until the ring is enabled.
        let source = &mut *state;
        assert!(!source.ring.send_peer_wake(&destination, &source.stats));
        drop(destination);
        assert!(pin.upgrade().is_some());
        assert_eq!(state.stats.in_flight_io.get(), 1);
        state
            .ring
            .inner
            .submitter()
            .register_enable_rings()
            .unwrap();
        let state = crate::runtime::submit_and_complete_io(state, false, false);
        assert_eq!(state.stats.in_flight_io.get(), 0);
        assert!(pin.upgrade().is_none());
        assert_eq!(
            target.get_next_cqe().unwrap().user_data().u64_(),
            UserData::IncomingMessage.encode().u64_()
        );
    }
}
