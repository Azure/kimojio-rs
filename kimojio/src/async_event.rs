// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! AsyncEvent is used to suspend tasks until a condition occurs.
//!
//! AsyncEvent can be set or reset. It is possible to wait until it is set,
//! causing the waiting task to suspend. When setting an AsyncEvent, you can
//! optionally choose how many "waiters" to wake up using set_wake_one() or
//! set_wake_n() (set() will wake up all waiters)
//!
//! # Usage
//!
//! ```
//! use kimojio::AsyncEvent;
//! use std::rc::Rc;
//! async fn example() {
//!     let e = Rc::new(AsyncEvent::new());
//!     e.reset();
//!     e.set();
//!     e.wait().await;
//! }
//! ```

use crate::task::{Task, TaskState};
use crate::task_ref::Waiter;
use crate::task_state_cell::TaskStateCellRef;
use crate::tracing::Events;
use crate::{CanceledError, Index, MutInPlaceCell, TimeoutError, operations};
use futures::future::FusedFuture;
use intrusive_collections::{LinkedList, LinkedListLink, intrusive_adapter};
use rustix_uring::Errno;
use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Resolve relative timeouts once, on the first poll, not when the caller
/// constructs the future or each time a waiter wakes.
pub(crate) trait IntoDeadline: Copy {
    fn into_deadline(self) -> Option<Instant>;
}

impl IntoDeadline for Option<Instant> {
    #[inline]
    fn into_deadline(self) -> Option<Instant> {
        self
    }
}

impl IntoDeadline for Option<Duration> {
    #[inline]
    fn into_deadline(self) -> Option<Instant> {
        self.map(|timeout| crate::clock_now() + timeout)
    }
}

/// An event that can be used to suspend tasks until a condition occurs.
///
/// `AsyncEvent` can be set or reset. Tasks can wait until it is set,
/// causing them to suspend. When setting an `AsyncEvent`, you can optionally
/// choose how many waiters to wake up using `set_wake_one()` or `set_wake_n()`
/// (plain `set()` will wake up all waiters).
#[derive(Debug, Default)]
pub struct AsyncEvent {
    state: Cell<bool>,
    waiting_tasks: WaitList,
}

// Ensure that AsyncEvent is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncEvent: !Send & !Sync));

impl AsyncEvent {
    /// Creates a new `AsyncEvent` in the reset (unset) state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new `AsyncEvent` with the specified initial state.
    pub fn with_state(state: bool) -> Self {
        Self {
            state: Cell::new(state),
            waiting_tasks: WaitList::new(),
        }
    }

    /// set the state of the event to "set" and wake up all waiters (if any).
    pub fn set(&self) {
        self.state.set(true);
        self.waiting_tasks.wake_all();
    }

    /// Returns true if AsyncEvent is set, false if it is reset.
    pub fn is_set(&self) -> bool {
        self.state.get()
    }

    /// Set the state of the event to "set" and wake up one waiter (if any).
    ///
    /// # Warning
    ///
    /// If there is more than one waiter and the woken waiter does not reset the
    /// event then some waiters may remain waiting while the event remains in
    /// the set state. When in doubt, just use `set`.
    ///
    /// Also note that using set_wake_one does not guarantee that only one
    /// waiter will be woken. If a waiter is polled for any reason and it finds
    /// the event in the right state then it will proceed anyway.
    pub fn set_wake_one(&self) {
        self.set_wake_n(1)
    }

    /// Set the state of the event to "set" and wake up to at most `count`
    /// waiters (if any).
    ///
    /// # Warning
    ///
    /// If there are more than `count` waiters on one of the woken waiters does
    /// not reset the event then some waiters may remain waiting while the event
    /// remains in the set state. When in doubt, just use `set`.
    ///
    /// Also note that using set_wake_n does not guarantee that only `count`
    /// waiters will be woken. If a waiter is polled for any reason and it finds
    /// the event in the right state then it will proceed anyway.
    pub fn set_wake_n(&self, count: usize) {
        self.state.set(true);
        self.waiting_tasks.wake_up_to(count);
    }

    /// Reset the event and wake all current waiters to recheck its state.
    pub fn reset(&self) {
        self.state.set(false);
        self.waiting_tasks.wake_all();
    }

    /// Wait for the event to be set. If it is already set, then this returns
    /// immediately. Otherwise it will wait until some other task sets the
    /// event.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe.
    /// A canceled waiter passes an available notification to other waiters.
    pub fn wait(&self) -> WaitAsyncEventFuture<'_> {
        WaitAsyncEventFuture {
            wait: WaitFuture::new(AsyncEventSource {
                event: self,
                expected_state: true,
            }),
        }
    }

    /// Wait for the event to be set or return immediately if it is already set.
    ///
    /// If the optional deadline is specified and the event is not set by that
    /// time, then this will return a timeout error.
    ///
    /// **Note:** When a virtual clock is active, the deadline comparison uses
    /// virtual time, but the sleep backing the deadline uses real kernel time
    /// unless a virtual sleep is selected (which happens when the `virtual-clock`
    /// feature is enabled). See [`sleep`](crate::operations::sleep) for details.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe.
    pub fn wait_with_deadline(
        &self,
        deadline: Option<Instant>,
    ) -> impl Future<Output = Result<(), TimeoutError>> {
        self.waiting_tasks
            .wait_until_with_deadline(move || self.is_set(), deadline)
    }

    /// Wait for the event to be set or return immediately if it is already set.
    ///
    /// If the optional timeout is specified and the event is not set after that
    /// amount of time, then this will return a timeout error.
    ///
    /// # Cancel safety
    ///
    /// This method is cancel safe.
    pub fn wait_with_timeout(
        &self,
        timeout: Option<Duration>,
    ) -> impl Future<Output = Result<(), TimeoutError>> {
        self.waiting_tasks
            .wait_until_with_deadline(move || self.is_set(), timeout)
    }

    /// Wait for the event to be reset. If it is already reset, then this returns
    /// immediately. Otherwise it will wait until some other task resets the
    /// event.
    pub fn wait_reset(&self) -> WaitAsyncEventFuture<'_> {
        WaitAsyncEventFuture {
            wait: WaitFuture::new(AsyncEventSource {
                event: self,
                expected_state: false,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn any_waiting(&self) -> bool {
        self.waiting_tasks.any_waiting()
    }
}

pin_project_lite::pin_project! {
    pub struct WaitAsyncEventFuture<'a> {
        #[pin]
        wait: WaitFuture<AsyncEventSource<'a>>,
    }
}

impl Future for WaitAsyncEventFuture<'_> {
    type Output = Result<(), CanceledError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project().wait.poll(cx) {
            Poll::Ready(Ok(_source)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(_canceled_error)) => Poll::Ready(Err(CanceledError {})),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl FusedFuture for WaitAsyncEventFuture<'_> {
    fn is_terminated(&self) -> bool {
        self.wait.is_terminated()
    }
}

pub struct WaitData {
    ticket: Cell<u64>,
    pub(crate) scope_slot: Cell<usize>,
    pub activity_id: Uuid,
    waker: Cell<Option<Waiter>>,
    pub task_id: Index,
    pub canceled: Cell<bool>,
    pub tag: u32,
    pub link: LinkedListLink,
}

intrusive_adapter!(pub WaitDataAdapter = Rc<WaitData>: WaitData { link => LinkedListLink });

impl WaitData {
    #[inline]
    fn notify(&self) {
        let state = TaskState::get();
        state.write_event(
            self.task_id,
            Events::AsyncWaitEnd {
                tag: self.tag,
                activity_id: self.activity_id,
            },
        );
        self.wake(state);
    }

    #[inline]
    pub(crate) fn wake<'a>(&self, state: TaskStateCellRef<'a>) -> TaskStateCellRef<'a> {
        match self.waker.take() {
            Some(waiter) => waiter.wake(state),
            None => state,
        }
    }
}

pub trait WaitSource: Unpin {
    fn is_complete(&self) -> bool;
    fn waiters(&self) -> &WaitList;
}

struct AsyncEventSource<'a> {
    event: &'a AsyncEvent,
    expected_state: bool,
}

impl WaitSource for AsyncEventSource<'_> {
    fn is_complete(&self) -> bool {
        self.event.state.get() == self.expected_state
    }

    fn waiters(&self) -> &WaitList {
        &self.event.waiting_tasks
    }
}

#[derive(Default)]
pub struct WaitList {
    wait_data: MutInPlaceCell<LinkedList<WaitDataAdapter>>,
    next_ticket: Cell<u64>,
}

struct Condition<'a, F> {
    waiters: &'a WaitList,
    ready: F,
}

impl<F: Fn() -> bool> WaitSource for &Condition<'_, F> {
    fn is_complete(&self) -> bool {
        (self.ready)()
    }

    fn waiters(&self) -> &WaitList {
        self.waiters
    }
}

impl WaitList {
    pub fn new() -> Self {
        Self {
            wait_data: MutInPlaceCell::new(LinkedList::new(WaitDataAdapter::new())),
            next_ticket: Cell::new(0),
        }
    }

    /// Wait for the owner's state to permit progress. Check again after dropping
    /// the waiter because a custom waker's destructor can change that state.
    pub(crate) async fn wait_until(&self, ready: impl Fn() -> bool) -> Result<(), CanceledError> {
        let condition = &Condition {
            waiters: self,
            ready,
        };
        while !condition.is_complete() {
            WaitFuture::new(condition).await?;
        }
        Ok(())
    }

    pub(crate) async fn wait_until_with_deadline(
        &self,
        ready: impl Fn() -> bool + Copy,
        deadline: impl IntoDeadline,
    ) -> Result<(), TimeoutError> {
        if ready() {
            return Ok(());
        }
        let Some(deadline) = deadline.into_deadline() else {
            return Ok(self.wait_until(ready).await?);
        };
        let condition = &Condition {
            waiters: self,
            ready,
        };
        loop {
            let remaining = deadline.saturating_duration_since(crate::clock_now());
            if remaining.is_zero() {
                return Err(TimeoutError::Timeout);
            }
            futures::select! {
                result = WaitFuture::new(condition) => {
                    result?;
                },
                result = operations::sleep(remaining) => if result == Err(Errno::CANCELED) {
                    return Err(TimeoutError::Canceled);
                }
            }
            if condition.is_complete() {
                return Ok(());
            }
        }
    }

    /// Returns whether any tasks are registered on this list.
    pub fn any_waiting(&self) -> bool {
        self.wait_data.use_mut(|wait_data| !wait_data.is_empty())
    }

    pub(crate) fn wake_one(&self) -> bool {
        let Some(wait) = self.wait_data.use_mut(|queue| queue.pop_front()) else {
            return false;
        };
        wait.notify();
        true
    }

    pub fn wake_all(&self) {
        self.wake_up_to(usize::MAX);
    }

    // A callback can remove or enqueue waits. Stop at the first new FIFO
    // ticket, even if the callback removed the original tail.
    fn wake_up_to(&self, count: usize) {
        let cutoff = self.next_ticket.get();
        for _ in 0..count {
            let Some(wait) = self.wait_data.use_mut(|queue| {
                if queue.front().get()?.ticket.get() >= cutoff {
                    return None;
                }
                queue.pop_front()
            }) else {
                break;
            };
            wait.notify();
        }
    }

    #[inline]
    fn register(&self, wait_data: &Rc<WaitData>) {
        if !wait_data.link.is_linked() {
            let ticket = self.next_ticket.get();
            self.next_ticket
                .set(ticket.checked_add(1).expect("wait ticket overflow"));
            wait_data.ticket.set(ticket);
            self.wait_data.use_mut(|waiting_tasks| {
                waiting_tasks.push_back(wait_data.clone());
            });

            TaskState::get().write_event(
                wait_data.task_id,
                Events::AsyncWaitStart {
                    tag: wait_data.tag,
                    activity_id: wait_data.activity_id,
                },
            );
        }
    }

    pub fn unregister(&self, wait_data: &Rc<WaitData>) {
        if wait_data.link.is_linked() {
            self.wait_data.use_mut(|waiting_tasks| {
                // SAFETY: the check for is_linked above ensures that
                // WaitData is still in the list, and waiting_tasks is
                // the only list that WaitData can be in.
                let mut cursor = unsafe { waiting_tasks.cursor_mut_from_ptr(wait_data.as_ref()) };
                cursor.remove();
            });
        }
    }
}

impl std::fmt::Debug for WaitList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitList").finish()
    }
}

pub struct TaskSource {
    pub task: Rc<Task>,
}

impl TaskSource {
    pub fn new(task: Rc<Task>) -> Self {
        Self { task }
    }

    pub fn task(&self) -> Rc<Task> {
        self.task.clone()
    }
}

impl WaitSource for TaskSource {
    fn is_complete(&self) -> bool {
        self.task.lifecycle.is_complete()
    }

    fn waiters(&self) -> &WaitList {
        &self.task.joining_tasks
    }
}

pub struct WaitFuture<Source: WaitSource> {
    source: Option<Source>,
    wait_data: Option<Rc<WaitData>>,
}

impl<Source: WaitSource> WaitFuture<Source> {
    pub fn new(source: Source) -> Self {
        Self {
            source: Some(source),
            wait_data: None,
        }
    }

    pub fn source(&self) -> Option<&Source> {
        self.source.as_ref()
    }

    #[inline]
    fn unregister(&mut self) {
        if let Some(wait) = self.wait_data.take() {
            self.source.as_ref().unwrap().waiters().unregister(&wait);
            // The I/O scope may retain this registration until scope exit.
            drop(wait.waker.take());
        }
    }

    fn cancel(&mut self) {
        if self.wait_data.is_some() {
            self.unregister();
            let source = self.source.as_ref().unwrap();
            if source.is_complete() {
                source.waiters().wake_all();
            }
        }
    }
}

impl<Source: WaitSource> Future for WaitFuture<Source> {
    type Output = Result<Source, CanceledError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this
            .wait_data
            .as_ref()
            .is_some_and(|wait| wait.canceled.get())
        {
            this.cancel();
            return Poll::Ready(Err(CanceledError {}));
        }

        let source = this
            .source
            .as_ref()
            .expect("It is not valid to poll a completed task.");
        if source.is_complete() {
            this.unregister();
            return Poll::Ready(Ok(this.source.take().unwrap()));
        }

        let task = TaskState::get().get_current_task();
        let wait = this.wait_data.get_or_insert_with(|| {
            Rc::new(WaitData {
                ticket: Cell::new(0),
                scope_slot: Cell::new(0),
                task_id: task.task_index,
                activity_id: task.activity_id.get(),
                tag: source as *const Source as u32,
                waker: Cell::new(None),
                canceled: Cell::new(false),
                link: LinkedListLink::new(),
            })
        });
        if let Some(saved) = wait.waker.take() {
            if saved.will_wake(cx.waker()) {
                wait.waker.set(Some(saved));
                task.register_wait(wait);
                return Poll::Pending;
            }
            drop(saved);
        }
        // Dropping the old waker or cloning its replacement can signal the
        // source or cancel an existing registration.
        let waiter = Waiter::new(&task, cx.waker());
        if wait.canceled.get() {
            this.cancel();
            return Poll::Ready(Err(CanceledError {}));
        }
        if source.is_complete() {
            this.unregister();
            return Poll::Ready(Ok(this.source.take().unwrap()));
        }
        wait.waker.set(Some(waiter));
        source.waiters().register(wait);
        task.register_wait(wait);
        Poll::Pending
    }
}

impl<Source: WaitSource> FusedFuture for WaitFuture<Source> {
    fn is_terminated(&self) -> bool {
        self.source.is_none()
    }
}

impl<Source: WaitSource> Drop for WaitFuture<Source> {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod test {
    use std::{
        cell::Cell,
        marker::PhantomData,
        pin::Pin,
        rc::Rc,
        task::{Context, Poll},
    };

    use futures::Future;

    use crate::{AsyncEvent, operations, run_test};

    use crate::test_support::{WakeCount, poll_counted};

    #[crate::test]
    async fn condition_wait_rechecks_readiness_after_each_wake() {
        use std::sync::{Arc, atomic::Ordering};

        let ready = Cell::new(false);
        let waiters = super::WaitList::new();
        let mut wait = std::pin::pin!(waiters.wait_until(|| ready.get()));
        let wakes = Arc::new(WakeCount::default());
        assert!(poll_counted(wait.as_mut(), &wakes).is_pending());

        waiters.wake_all();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(poll_counted(wait.as_mut(), &wakes).is_pending());

        ready.set(true);
        waiters.wake_all();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 2);
        assert_eq!(poll_counted(wait, &wakes), Poll::Ready(Ok(())));
    }

    #[crate::test]
    async fn task_completion_notifies_pending_join() {
        use std::sync::{Arc, atomic::Ordering};

        let mut task = std::pin::pin!(operations::spawn_task(async { 42 }));
        let wakes = Arc::new(WakeCount::default());
        assert!(poll_counted(task.as_mut(), &wakes).is_pending());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);

        // Drive the child independently of the join notification under test.
        for _ in 0..100 {
            operations::yield_io().await;
            if task.is_complete() {
                break;
            }
        }
        assert!(task.is_complete());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(matches!(poll_counted(task, &wakes), Poll::Ready(Ok(42))));
    }

    fn assert_cancel_handoff(first: impl Future, second: impl Future, release: impl FnOnce()) {
        let first_wakes = std::sync::Arc::new(WakeCount::default());
        let second_wakes = std::sync::Arc::new(WakeCount::default());
        let mut first = Box::pin(first);
        let mut second = Box::pin(second);
        assert!(poll_counted(first.as_mut(), &first_wakes).is_pending());
        assert!(poll_counted(second.as_mut(), &second_wakes).is_pending());
        release();
        assert_eq!(first_wakes.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(second_wakes.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(first);
        assert_eq!(second_wakes.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(poll_counted(second.as_mut(), &second_wakes).is_ready());
    }

    #[crate::test]
    async fn canceled_mutex_waiter_passes_wakeup() {
        let lock = crate::AsyncLock::new(());
        let guard = lock.lock().await.unwrap();
        assert_cancel_handoff(lock.lock(), lock.lock(), || drop(guard));
        let guard = lock.lock().await.unwrap();
        assert_cancel_handoff(
            lock.lock_with_deadline(None),
            lock.lock_with_deadline(None),
            || drop(guard),
        );
    }

    #[crate::test]
    async fn canceled_semaphore_waiter_passes_wakeup() {
        let semaphore = crate::AsyncSemaphore::new(0);
        assert_cancel_handoff(semaphore.acquire(), semaphore.acquire(), || {
            semaphore.release()
        });
    }

    #[crate::test]
    async fn canceled_writer_passes_wakeup() {
        let lock = crate::AsyncReaderWriterLock::new(());
        let guard = lock.lock_write().await.unwrap();
        assert_cancel_handoff(lock.lock_write(), lock.lock_write(), || drop(guard));
    }

    #[crate::test]
    async fn canceled_writer_wakes_readers() {
        let lock = crate::AsyncReaderWriterLock::new(());
        let guard = lock.lock_write().await.unwrap();
        assert_cancel_handoff(lock.lock_write(), lock.lock_read(), || drop(guard));
    }

    #[crate::test]
    async fn completed_wait_does_not_consume_the_next_wake() {
        use futures::future::FusedFuture;
        use std::sync::{Arc, atomic::Ordering};

        let event = AsyncEvent::new();
        let first_wakes = Arc::new(WakeCount::default());
        let second_wakes = Arc::new(WakeCount::default());
        let mut first = Box::pin(event.wait());
        let mut second = Box::pin(event.wait_reset());
        assert!(poll_counted(first.as_mut(), &first_wakes).is_pending());
        assert!(!first.is_terminated());
        assert!(event.any_waiting());
        event.set_wake_n(0);
        assert_eq!(
            poll_counted(first.as_mut(), &first_wakes),
            Poll::Ready(Ok(()))
        );
        assert!(first.is_terminated());
        assert!(!event.any_waiting());
        assert!(poll_counted(second.as_mut(), &second_wakes).is_pending());
        event.reset();
        assert_eq!(first_wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(second_wakes.0.load(Ordering::SeqCst), 1);
    }

    #[crate::test]
    async fn dropping_a_scoped_wait_releases_its_waker_before_cancellation() {
        use std::sync::{Arc, atomic::Ordering};

        let wakes = Arc::new(WakeCount::default());
        operations::io_scope(async || {
            let event = AsyncEvent::new();
            let mut wait = Box::pin(event.wait());
            assert!(poll_counted(wait.as_mut(), &wakes).is_pending());
            drop(wait);
            assert_eq!(Arc::strong_count(&wakes), 1);
            operations::io_scope_cancel();
        })
        .await;
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    }

    #[crate::test]
    async fn repoll_with_same_waker_registers_in_new_scope() {
        use std::sync::{Arc, atomic::Ordering};

        let event = AsyncEvent::new();
        let wakes = Arc::new(WakeCount::default());
        let mut wait = Box::pin(event.wait());
        assert!(poll_counted(wait.as_mut(), &wakes).is_pending());
        operations::io_scope(async || {
            assert!(poll_counted(wait.as_mut(), &wakes).is_pending());
        })
        .await;
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            poll_counted(wait.as_mut(), &wakes),
            Poll::Ready(Err(_))
        ));
    }

    #[crate::test]
    async fn wake_all_does_not_wake_a_wait_registered_by_a_callback() {
        use std::sync::{Arc, atomic::Ordering};
        use std::task::{Wake, Waker};

        type Wait = Pin<Box<dyn Future<Output = ()>>>;
        thread_local! {
            static NEXT: std::cell::RefCell<Option<Wait>> = const { std::cell::RefCell::new(None) };
        }
        struct Register(Arc<WakeCount>);
        impl Wake for Register {
            fn wake(self: Arc<Self>) {
                let waker = Waker::from(self.0.clone());
                NEXT.with_borrow_mut(|next| {
                    let wait = next.as_mut().unwrap();
                    assert!(
                        wait.as_mut()
                            .poll(&mut Context::from_waker(&waker))
                            .is_pending()
                    );
                });
            }
        }

        let event = Rc::new(AsyncEvent::new());
        let other = event.clone();
        NEXT.set(Some(Box::pin(
            async move { other.wait_reset().await.unwrap() },
        )));
        let mut first = Box::pin(event.wait());
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::new(Register(wakes.clone())));
        assert!(
            first
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let mut second = Box::pin(event.wait());
        let second_wakes = Arc::new(WakeCount::default());
        assert!(poll_counted(second.as_mut(), &second_wakes).is_pending());
        event.set();
        let next = NEXT.take().unwrap();
        assert_eq!(second_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        event.reset();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        crate::test_support::assert_ready(next);
    }

    #[crate::test]
    async fn cancellation_waker_can_cancel_the_same_scope() {
        struct CancelAgain;
        impl std::task::Wake for CancelAgain {
            fn wake(self: std::sync::Arc<Self>) {
                operations::io_scope_cancel();
            }
        }

        operations::io_scope(async || {
            let event = AsyncEvent::new();
            let mut wait = std::pin::pin!(event.wait());
            let waker = std::task::Waker::from(std::sync::Arc::new(CancelAgain));
            let mut cx = Context::from_waker(&waker);
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            operations::io_scope_cancel();
            assert!(matches!(wait.poll(&mut cx), Poll::Ready(Err(_))));
        })
        .await;
    }

    #[crate::test]
    async fn event_set_during_waker_clone_is_not_missed() {
        use std::task::{RawWaker, RawWakerVTable, Waker};

        thread_local! {
            static EVENT: AsyncEvent = AsyncEvent::new();
        }
        static SET_ON_CLONE: RawWakerVTable = RawWakerVTable::new(
            |data| {
                EVENT.with(AsyncEvent::set);
                RawWaker::new(data, &SET_ON_CLONE)
            },
            |_| {},
            |_| {},
            |_| {},
        );
        // SAFETY: The callbacks only access thread-local state and never dereference data.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &SET_ON_CLONE)) };
        EVENT.with(|event| {
            event.reset();
            let mut wait = std::pin::pin!(event.wait());
            assert!(matches!(
                wait.as_mut().poll(&mut Context::from_waker(&waker)),
                Poll::Ready(Ok(()))
            ));
            assert!(!event.waiting_tasks.any_waiting());
        });
    }

    #[crate::test]
    async fn cancellation_error_passes_wakeup_before_future_drop() {
        let event = AsyncEvent::new();
        let first_wakes = std::sync::Arc::new(WakeCount::default());
        let second_wakes = std::sync::Arc::new(WakeCount::default());
        let mut first = Box::pin(event.wait());
        operations::io_scope(async || {
            assert!(poll_counted(first.as_mut(), &first_wakes).is_pending());
            operations::io_scope_cancel();
        })
        .await;
        let mut second = Box::pin(event.wait());
        assert!(poll_counted(second.as_mut(), &second_wakes).is_pending());
        event.set_wake_one();
        assert_eq!(second_wakes.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(matches!(
            poll_counted(first.as_mut(), &first_wakes),
            Poll::Ready(Err(crate::CanceledError {}))
        ));
        assert_eq!(second_wakes.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(poll_counted(second.as_mut(), &second_wakes).is_ready());
    }

    #[crate::test]
    async fn canceled_waiter_does_not_signal_an_unavailable_event() {
        let event = AsyncEvent::new();
        let wakes = std::sync::Arc::new(WakeCount::default());
        let mut first = Box::pin(event.wait());
        let mut second = Box::pin(event.wait());
        assert!(poll_counted(first.as_mut(), &wakes).is_pending());
        assert!(poll_counted(second.as_mut(), &wakes).is_pending());
        drop(first);
        assert_eq!(wakes.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(poll_counted(second.as_mut(), &wakes).is_pending());
    }

    #[test]
    fn event_test_set_reset() {
        run_test("event_test_set", async {
            let e = AsyncEvent::new();
            e.set();
            e.wait().await.unwrap();
            e.reset();
            e.wait_reset().await.unwrap();
        })
    }

    #[test]
    fn event_test_wait() {
        run_test("event_test_wait", async {
            let e1 = Rc::new(AsyncEvent::new());
            let e2 = Rc::new(AsyncEvent::new());
            let x = Rc::new(Cell::new(0usize));
            let task = {
                let e1 = e1.clone();
                let e2 = e2.clone();
                let x = x.clone();
                operations::spawn_task(async move {
                    x.set(1);
                    e1.set();
                    e2.wait().await.unwrap();
                    x.set(2);
                })
            };
            assert_eq!(0, x.get());
            e1.wait().await.unwrap();
            assert_eq!(1, x.get());
            e2.set();
            task.await.unwrap();
            assert_eq!(2, x.get());
        })
    }

    #[test]
    fn event_test_set_wake_n() {
        run_test("event_test_set_wake_n", async {
            let e1 = Rc::new(AsyncEvent::new());
            let x = Rc::new(Cell::new(0usize));
            let y = Rc::new(Cell::new(0usize));
            let ready = Rc::new(AsyncEvent::new());
            let tasks: Vec<_> = (0..10)
                .map(|_| {
                    let e1 = e1.clone();
                    let x = x.clone();
                    let y = y.clone();
                    let ready = ready.clone();
                    operations::spawn_task(async move {
                        y.set(y.get() + 1);
                        if y.get() == 10 {
                            ready.set();
                        }
                        e1.wait().await.unwrap();
                        x.set(x.get() + 1);
                    })
                })
                .collect();

            ready.wait().await.unwrap();
            assert_eq!(0, x.get());
            e1.set_wake_one();
            wait_for_n(&x, 1).await;
            e1.set();
            for task in tasks {
                task.await.unwrap();
            }
            wait_for_n(&x, 10).await;
        })
    }

    async fn wait_for_n(x: &Cell<usize>, n: usize) {
        for _ in 0..100 {
            if n == x.get() {
                return;
            }
            operations::yield_io().await;
        }
        panic!();
    }

    #[crate::test]
    async fn async_event_select() {
        let e1 = Rc::new(AsyncEvent::new());
        let e2 = Rc::new(AsyncEvent::new());

        let task = {
            let e1 = e1.clone();
            let e2 = e2.clone();
            operations::spawn_task(async move {
                let mut one = false;
                let mut two = false;
                let mut f1 = e1.wait();
                let mut f2 = e2.wait();
                while !one || !two {
                    futures::select! {
                        _ = f1 => {
                            assert!(!one);
                            one = true;
                        },
                        _ = f2 => {
                            assert!(!two);
                            two = true;
                        },
                    };
                }
            })
        };

        e1.set();
        e2.set();
        task.await.unwrap();
    }

    pin_project_lite::pin_project! {
        struct DoublePollFuture<F: Future> {
            #[pin]
            e: F,
            count: usize,
        }
    }

    impl<F: Future> Future for DoublePollFuture<F> {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if self.count < 2 {
                let this = self.project();
                match this.e.poll(cx) {
                    Poll::Ready(_) => {
                        // nasty.. poll it again
                        *this.count += 1;
                        if *this.count < 2 {
                            // returning pending but it is ready
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        } else {
                            Poll::Ready(())
                        }
                    }
                    Poll::Pending => Poll::Pending,
                }
            } else {
                Poll::Ready(())
            }
        }
    }

    #[crate::test]
    async fn async_event_await_same_future_twice() {
        let e1 = AsyncEvent::default();
        let mut fut = e1.wait();
        futures::select! {
            _ = fut => panic!("should not complete"),
            _ = operations::nop() => (),
        }
        futures::select! {
            _ = fut => panic!("should not complete"),
            _ = operations::nop() => (),
        }
        e1.set();
        fut.await.unwrap();
    }

    #[crate::test]
    #[should_panic(expected = "It is not valid to poll a completed task.")]
    async fn async_event_await_awaited_event() {
        let e1 = AsyncEvent::default();
        e1.set();
        let double = DoublePollFuture {
            e: e1.wait(),
            count: 0,
        };
        double.await;
    }

    struct PollTwiceFuture<'a, F: Future + 'a> {
        e: F,
        _marker: PhantomData<&'a ()>,
    }

    impl<'a, F: Future + 'a> Future for PollTwiceFuture<'a, F> {
        type Output = F::Output;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut e = unsafe { self.map_unchecked_mut(|f| &mut f.e) };
            match e.as_mut().poll(cx) {
                Poll::Ready(x) => Poll::Ready(x),
                Poll::Pending => e.poll(cx),
            }
        }
    }

    #[crate::test]
    async fn async_event_await_poll_pending() {
        let e1 = Rc::new(AsyncEvent::default());
        let e2: Rc<AsyncEvent> = e1.clone();
        let t = operations::spawn_task(async move {
            let twice = PollTwiceFuture {
                e: e2.wait(),
                _marker: PhantomData,
            };
            twice.await.unwrap();
        });
        operations::yield_io().await;
        e1.set();
        t.await.unwrap();
    }

    #[crate::test]
    async fn async_event_await_rearm() {
        let e1 = Rc::new(AsyncEvent::default());
        let e2 = Rc::new(AsyncEvent::default());
        let e3 = Rc::new(AsyncEvent::default());
        let e4 = Rc::new(AsyncEvent::default());

        let e1_clone = e1.clone();
        let e2_clone = e2.clone();
        let e3_clone = e3.clone();
        let e4_clone = e4.clone();
        let f1 = &mut e1_clone.wait();
        let f2 = &mut e2_clone.wait();
        let f3 = &mut e3_clone.wait();
        let f4 = &mut e4_clone.wait();

        use futures::future::FusedFuture;
        async fn do_select<F: FusedFuture + Future + Unpin>(
            mut f1: &mut F,
            mut f2: &mut F,
            mut f3: &mut F,
            mut f4: &mut F,
        ) -> u32 {
            futures::select!(
                _ = f1 => 1,
                _ = f2 => 2,
                _ = f3 => 3,
                _ = f4 => 4,
            )
        }

        e4.set();
        assert_eq!(do_select(f1, f2, f3, f4).await, 4);
        e3.set();
        assert_eq!(do_select(f1, f2, f3, f4).await, 3);
        e2.set();
        assert_eq!(do_select(f1, f2, f3, f4).await, 2);
        e1.set();
        assert_eq!(do_select(f1, f2, f3, f4).await, 1);
    }

    #[crate::test]
    async fn async_event_await_drop() {
        let e = Rc::new(AsyncEvent::default());

        let e1 = e.clone();
        let e2 = e.clone();

        let mut f1 = e1.wait();
        let mut f2 = e2.wait();

        // force poll of f1
        futures::select!(
            _ = f1 => (),
            _ = f2 => (),
            _ = operations::nop() => ()
        );

        drop(f1);

        e.set();

        f2.await.unwrap();
    }
}
