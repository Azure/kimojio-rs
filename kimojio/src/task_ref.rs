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

/// Only this identity crosses threads. It owns neither the future nor the runtime.
pub(crate) struct TaskWake {
    index: Index,
    owner: ThreadId,
    runtime: Arc<Wake>,
    queued: AtomicBool,
}

/// Keep the exact waker passed to poll. Recreating it in another codegen
/// unit can change its vtable and break `will_wake` comparisons.
pub(crate) struct LocalWake {
    identity: Arc<TaskWake>,
    pub(crate) waker: Waker,
}

impl LocalWake {
    pub(crate) fn new(index: Index, owner: ThreadId, runtime: &Arc<Wake>) -> Self {
        let identity = Arc::new(TaskWake {
            index,
            owner,
            runtime: runtime.clone(),
            queued: AtomicBool::new(false),
        });
        Self {
            waker: identity.clone().into(),
            identity,
        }
    }

    pub(crate) fn index(&self) -> Index {
        self.identity.index
    }

    pub(crate) fn can_reuse(&self) -> bool {
        // `identity` and `waker` each own one Arc. Every queued wake and
        // escaped waker holds another. We never create Weak<TaskWake>, so
        // once only this pair remains no other thread can acquire a clone.
        Arc::strong_count(&self.identity) == 2
    }
}

impl TaskWake {
    fn schedule(self: &Arc<Self>, state: &mut TaskState) {
        if let Some(task) = state.tasks.get(self.index)
            && task
                .wake
                .borrow()
                .as_ref()
                .is_some_and(|wake| Arc::ptr_eq(self, &wake.identity))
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
            Self::Local(task) => task.upgrade().is_some_and(|task| task.will_wake(waker)),
            Self::Custom(saved) => saved.will_wake(waker),
        }
    }

    #[inline]
    pub(crate) fn new(task: &Rc<Task>, waker: &Waker) -> Self {
        if task.will_wake(waker) {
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
    async fn concurrent_wakes_of_one_task_keep_making_progress() {
        use std::{sync::Barrier, time::Duration};

        const WORKERS: usize = 4;
        let start = Arc::new(Barrier::new(WORKERS));
        let (published, messages) = mpsc::channel();
        let mut senders = Vec::new();
        let mut workers = Vec::new();
        for _ in 0..WORKERS {
            let (tx, rx) = mpsc::channel::<Waker>();
            senders.push(tx);
            let start = start.clone();
            let published = published.clone();
            workers.push(std::thread::spawn(move || {
                for waker in rx {
                    start.wait();
                    published.send(()).unwrap();
                    waker.wake();
                }
            }));
        }

        let task = spawn_task(async move {
            for _ in 0..128 {
                let mut remaining = 0;
                poll_fn(|cx| {
                    if remaining == 0 {
                        remaining = WORKERS;
                        for tx in &senders {
                            tx.send(cx.waker().clone()).unwrap();
                        }
                        return Poll::Pending;
                    }
                    // Wakes may coalesce. Count messages, not polls.
                    remaining -= messages.try_iter().count();
                    if remaining == 0 {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
        });
        crate::operations::timeout_at(crate::clock_now() + Duration::from_secs(5), task)
            .await
            .expect("concurrent wakes stalled")
            .unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[crate::test]
    async fn abort_drops_future_on_owner_while_remote_thread_holds_waker() {
        let owner = std::thread::current().id();
        let (dropped, observed) = mpsc::channel();
        let (tx, rx) = mpsc::channel::<Waker>();
        let (ready, received) = futures::channel::oneshot::channel();
        let (release, held) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let waker = rx.recv().unwrap();
            ready.send(()).unwrap();
            held.recv().unwrap();
            drop(waker);
        });
        let task = spawn_task(async move {
            let _guard = scopeguard::guard(dropped, |tx| {
                tx.send(std::thread::current().id()).unwrap();
            });
            let waker = poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
            tx.send(waker).unwrap();
            std::future::pending::<()>().await;
        });
        received.await.unwrap();
        task.abort();
        assert!(task.await.is_err());
        assert_eq!(observed.try_recv().unwrap(), owner);
        release.send(()).unwrap();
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
        check_stale_waker(Some(stale)).await;
    }

    #[crate::test]
    async fn queued_remote_wake_does_not_poll_a_replacement_task() {
        spawn_task(poll_fn(|cx| {
            // Run the joiner and its replacement before the next I/O pass
            // dispatches the wake. Only the queue retains the old identity.
            crate::operations::set_high_priority(true);
            let waker = cx.waker().clone();
            std::thread::spawn(move || waker.wake()).join().unwrap();
            Poll::Ready(())
        }))
        .await
        .unwrap();
        crate::operations::set_high_priority(true);
        check_stale_waker(None).await;
    }

    async fn check_stale_waker(stale: Option<Waker>) {
        let polls = Rc::new(Cell::new(0));
        let count = polls.clone();
        let replacement = spawn_task(poll_fn(move |_| {
            count.set(count.get() + 1);
            if count.get() == 1 {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        }));
        crate::operations::set_high_priority(false);
        yield_io().await;
        assert_eq!(polls.get(), 1);
        if let Some(stale) = stale {
            stale.wake_by_ref();
            std::thread::spawn(move || stale.wake()).join().unwrap();
        }
        for _ in 0..3 {
            yield_io().await;
        }
        assert_eq!(polls.get(), 1);
        replacement.abort();
        assert!(replacement.await.is_err());
    }

    #[test]
    fn retained_waker_cannot_wake_the_same_slot_in_a_later_run() {
        let stale = crate::run(0, async {
            spawn_task(poll_fn(|cx| Poll::Ready(cx.waker().clone())))
                .await
                .unwrap()
        })
        .unwrap()
        .unwrap();
        crate::run(0, check_stale_waker(Some(stale)))
            .unwrap()
            .unwrap();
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
