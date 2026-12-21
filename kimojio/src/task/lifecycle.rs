// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    cell::Cell,
    mem::MaybeUninit,
    pin::Pin,
    task::{Context, Poll},
};

use super::{FutureOrResult, TaskFuture, TaskReadyState};
use crate::MutInPlaceCell;

/// Tracks whether the runtime should poll the task and who can claim its result.
///
/// A task can wake itself or drop its own handle while `poll` holds a mutable
/// borrow of the future. A single enum containing the future would require a
/// second borrow to record either change. Separate cells let both operations
/// leave the pinned future alone.
///
/// The fields can represent invalid combinations, so only this module changes
/// them. A task that can still run must have storage, even when detached.
/// Completion alone must keep the result available to the joiner. Once both
/// `finish` and `detach` have run, in either order, `active_state` must be
/// `None`: a retained waker can keep the task alive but cannot claim its result.
/// Taking a result through the handle consumes the value, not the storage.
pub(crate) struct TaskLifecycle {
    ready: Cell<TaskReadyState>,
    detached: Cell<bool>,
    active_state: MutInPlaceCell<Option<Pin<Box<dyn FutureOrResult>>>>,
}

impl TaskLifecycle {
    pub(super) fn new(future: impl Future + 'static) -> Self {
        Self {
            ready: Cell::new(TaskReadyState::Ready),
            detached: Cell::new(false),
            active_state: MutInPlaceCell::new(Some(Box::pin(TaskFuture::Future { future }))),
        }
    }

    pub(crate) fn state(&self) -> TaskReadyState {
        self.ready.get()
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.state() == TaskReadyState::Complete
    }

    /// Returns true if the scheduler must add a queue entry.
    #[must_use]
    pub(super) fn schedule(&self) -> bool {
        match self.state() {
            // A running task can queue its next poll before returning Pending.
            TaskReadyState::Running | TaskReadyState::Suspend => {
                self.ready.set(TaskReadyState::Ready);
                true
            }
            // Coalesce duplicate wakes and ignore late I/O completions.
            TaskReadyState::Ready | TaskReadyState::Aborted | TaskReadyState::Complete => false,
            TaskReadyState::Unknown => unreachable!(),
        }
    }

    /// Cancellation runs in the target task's context. A running task handles
    /// it when poll returns, and a ready task already has a queue entry.
    /// Returns true only for a suspended task that needs to be queued.
    #[must_use]
    pub(super) fn abort(&self) -> bool {
        match self.state() {
            state @ (TaskReadyState::Suspend | TaskReadyState::Running | TaskReadyState::Ready) => {
                self.ready.set(TaskReadyState::Aborted);
                state == TaskReadyState::Suspend
            }
            TaskReadyState::Aborted | TaskReadyState::Complete => false,
            TaskReadyState::Unknown => unreachable!(),
        }
    }

    pub(super) fn start_running(&self) {
        // A queued task may have been aborted or completed after a self-wake.
        if self.state() == TaskReadyState::Ready {
            self.ready.set(TaskReadyState::Running);
        }
    }

    pub(crate) fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        // A combinator need not poll any of its children when the task wakes.
        if self.state() == TaskReadyState::Aborted {
            self.abort_with("Task aborted");
            return Poll::Ready(());
        }
        let poll = self
            .active_state
            .use_mut(|state| state.as_mut().unwrap().as_mut().poll(cx));
        match self.state() {
            TaskReadyState::Aborted => {
                // A self-abort wins even if the task returned a value.
                self.abort_with("Task aborted");
                Poll::Ready(())
            }
            TaskReadyState::Running if poll.is_pending() => {
                self.ready.set(TaskReadyState::Suspend);
                Poll::Pending
            }
            // A task that woke itself already has a queue entry.
            _ => poll,
        }
    }

    pub(crate) fn shutdown(&self) {
        let reason = if self.state() == TaskReadyState::Aborted {
            "Task aborted"
        } else {
            "task aborted: runtime shutdown while I/O or wait was pending"
        };
        self.abort_with(reason);
        self.finish();
    }

    fn abort_with(&self, message: &'static str) {
        // Give the joiner the same error as a caught panic without panicking.
        // We can use Pending<()> in place of the original future type because
        // Err never writes () into the caller's output storage.
        let failed = TaskFuture::<std::future::Pending<()>>::Result {
            result: Some(Err(Box::new(message))),
        };
        let old = self
            .active_state
            .use_mut(|state| state.replace(Box::pin(failed)));
        // Release the cell before running user destructors and cancelling I/O.
        drop(old);
    }

    pub(crate) fn detach(&self) {
        self.detached.set(true);
        self.discard_unclaimed_result();
    }

    pub(super) fn finish(&self) {
        debug_assert!(!self.is_complete());
        self.ready.set(TaskReadyState::Complete);
        self.discard_unclaimed_result();
    }

    fn discard_unclaimed_result(&self) {
        if self.detached.get() && self.is_complete() {
            // Remove the result before its destructor can re-enter the runtime.
            let result = self.active_state.use_mut(Option::take);
            drop(result);
        }
    }

    pub(crate) fn result<T>(&self) -> Option<Result<T, Box<dyn std::any::Any + Send + 'static>>> {
        self.active_state.use_mut(|state| {
            let state = state.as_mut()?;
            let mut result: MaybeUninit<T> = MaybeUninit::uninit();
            // SAFETY: The original future produces T, and `result` provides storage
            // for T. The placeholder from `abort_with` never writes to that storage.
            match unsafe { state.as_mut().result(result.as_mut_ptr() as *mut ()) } {
                Some(Ok(())) => {
                    // SAFETY: `Some(Ok(()))` guarantees that `result` contains a T.
                    let result = unsafe { result.assume_init() };
                    Some(Ok(result))
                }
                Some(Err(e)) => Some(Err(e)),
                None => None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::{Rc, Weak};

    #[test]
    fn detach_during_poll_preserves_the_future_until_completion() {
        let dropped = Rc::new(Cell::new(false));
        let result = scopeguard::guard(dropped.clone(), |flag| flag.set(true));
        let task = Rc::new_cyclic(|weak: &Weak<TaskLifecycle>| {
            let weak = weak.clone();
            TaskLifecycle::new(async move {
                let task = weak.upgrade().unwrap();
                task.detach();
                assert!(task.schedule());
                futures::pending!();
                result
            })
        });
        let mut cx = Context::from_waker(std::task::Waker::noop());
        task.start_running();
        assert!(task.poll(&mut cx).is_pending());
        assert!(!task.schedule(), "the self-wake already queued this task");
        task.start_running();
        assert!(task.poll(&mut cx).is_ready());
        assert!(!dropped.get());
        task.finish();
        assert!(dropped.get());
        assert!(!task.schedule());
    }
}
