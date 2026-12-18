// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Index, Task, remote_event::Wake, task::TaskState, task_state_cell::TaskStateCellRef};
use std::{
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::AcqRel},
    },
    task::Waker,
    thread::ThreadId,
};

/// Only this identity crosses threads. A retained waker owns neither the
/// future nor the runtime, and its allocation distinguishes reused slots.
pub(crate) struct TaskWake {
    pub(crate) index: Index,
    owner: ThreadId,
    runtime: Arc<Wake>,
    queued: AtomicBool,
}

impl TaskWake {
    pub(crate) fn new(index: Index, owner: ThreadId, runtime: &Arc<Wake>) -> Arc<Self> {
        Arc::new(Self {
            index,
            owner,
            runtime: runtime.clone(),
            queued: AtomicBool::new(false),
        })
    }

    fn schedule(self: &Arc<Self>, state: &mut TaskState) {
        if let Some(task) = state.tasks.get(self.index)
            && Arc::ptr_eq(self, &task.wake)
        {
            state.schedule_io(task.clone());
        }
    }

    pub(crate) fn dispatch(self: &Arc<Self>, state: &mut TaskState) {
        // Acquire even coalesced wakes before polling. A later wake queues anew.
        self.queued.swap(false, AcqRel);
        self.schedule(state);
    }
}

impl std::task::Wake for TaskWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if std::thread::current().id() == self.owner
            && TaskState::try_with_mut(|state| self.schedule(state)).is_some()
        {
            return;
        }
        if !self.queued.swap(true, AcqRel) {
            self.runtime.enqueue(self.clone());
        }
    }
}

/// Native I/O and waits stay local. Preserve a combinator's own waker when
/// it needs to select which child to poll.
pub(crate) enum Waiter {
    Local(Weak<Task>),
    Custom(Waker),
}

impl Waiter {
    #[inline]
    pub(crate) fn will_wake(&self, waker: &Waker) -> bool {
        match self {
            Self::Local(task) => task
                .upgrade()
                .is_some_and(|task| task.waker.will_wake(waker)),
            Self::Custom(saved) => saved.will_wake(waker),
        }
    }

    #[inline]
    pub(crate) fn new(task: &Rc<Task>, waker: &Waker) -> Self {
        if waker.will_wake(&task.waker) {
            Self::Local(Rc::downgrade(task))
        } else {
            Self::Custom(waker.clone())
        }
    }

    #[inline]
    pub(crate) fn wake(self, mut state: TaskStateCellRef<'_>) -> TaskStateCellRef<'_> {
        match self {
            Self::Local(task) => {
                if let Some(task) = task.upgrade() {
                    state.schedule_io(task);
                }
            }
            Self::Custom(waker) => {
                let cell = state.into_inner();
                waker.wake();
                return cell.borrow_mut();
            }
        }
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{spawn_task, yield_io};
    use std::{cell::Cell, future::poll_fn, sync::mpsc, task::Poll};

    #[crate::test]
    async fn remote_wakes_during_and_between_polls_keep_the_future_local() {
        let (tx, rx) = mpsc::channel::<Waker>();
        let worker = std::thread::spawn(move || {
            for waker in rx {
                let copy = waker.clone();
                drop(waker);
                copy.wake_by_ref();
                copy.wake();
            }
        });
        let owner = std::thread::current().id();
        let polls = Rc::new(Cell::new(0));
        poll_fn(|cx| {
            assert_eq!(std::thread::current().id(), owner);
            polls.set(polls.get() + 1);
            if polls.get() == 128 {
                return Poll::Ready(());
            }
            tx.send(cx.waker().clone()).unwrap();
            Poll::Pending
        })
        .await;
        drop(tx);
        worker.join().unwrap();
    }

    #[crate::test]
    async fn self_wake_works_even_during_a_scheduler_borrow() {
        let mut polls = 0;
        poll_fn(|cx| {
            polls += 1;
            match polls {
                1 => cx.waker().wake_by_ref(),
                2 => {
                    let _borrow = TaskState::get();
                    cx.waker().wake_by_ref();
                }
                _ => return Poll::Ready(()),
            }
            Poll::Pending
        })
        .await;
    }

    #[crate::test]
    async fn stale_wakes_do_not_poll_a_replacement_task() {
        let stale = spawn_task(poll_fn(|cx| Poll::Ready(cx.waker().clone())))
            .await
            .unwrap();
        let polls = Rc::new(Cell::new(0));
        let count = polls.clone();
        let replacement = spawn_task(poll_fn(move |_| {
            count.set(count.get() + 1);
            Poll::<()>::Pending
        }));
        yield_io().await;
        assert_eq!(polls.get(), 1);
        stale.wake_by_ref();
        std::thread::spawn(move || stale.wake()).join().unwrap();
        for _ in 0..3 {
            yield_io().await;
        }
        assert_eq!(polls.get(), 1);
        replacement.abort();
        assert!(replacement.await.is_err());
    }

    #[test]
    fn waker_outlives_owner_thread() {
        let stale = std::thread::spawn(|| {
            crate::run(0, poll_fn(|cx| Poll::Ready(cx.waker().clone())))
                .unwrap()
                .unwrap()
        })
        .join()
        .unwrap();
        stale.wake_by_ref();
        stale.wake();
    }
}
