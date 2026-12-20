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

/// Scheduling and detachment can change while the future is borrowed by poll.
/// Only a completed, detached task can release its storage.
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
            TaskReadyState::Running | TaskReadyState::Suspend => {
                self.ready.set(TaskReadyState::Ready);
                true
            }
            TaskReadyState::Ready | TaskReadyState::Aborted | TaskReadyState::Complete => false,
            TaskReadyState::Unknown => unreachable!(),
        }
    }

    /// Only suspended tasks need a new queue entry to process cancellation.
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
        self.abort_with("task aborted: runtime shutdown while I/O or wait was pending");
    }

    fn abort_with(&self, message: &'static str) {
        // The placeholder only returns an error, never a value of the erased output type.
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
