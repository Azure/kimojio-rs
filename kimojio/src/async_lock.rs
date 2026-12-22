// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! A mutex shared by tasks on one thread. A wake invites a retry, not access.

// Safety invariant: only a guard can access the initialized T in `value`.
// `try_lock` is the only guard constructor. It changes false to true before
// returning a guard, with no suspension or callback in between. The lock is
// !Sync, so another thread cannot race this transition. All async paths retry
// `try_lock`, even after a wake. Canceling a wait grants no access.
//
// The guard is neither Copy nor Clone. Only its destructor clears `locked`,
// after all borrows of the guard have ended. Forgetting it leaves the lock
// held. A waiter may reenter during wake, so the destructor must not touch
// `value` or change ownership again after clearing `locked`.
use std::{
    borrow::{Borrow, BorrowMut},
    cell::{Cell, UnsafeCell},
    ops::{Deref, DerefMut},
    time::{Duration, Instant},
};

use crate::{CanceledError, TimeoutError, async_event::WaitList};

/// An async-aware mutex for single-threaded, multi-task environments.
///
/// `AsyncLock` provides interior mutability with exclusive access guarantees.
/// Only one `AsyncLockRef` can be live at any time. Other tasks attempting
/// to acquire the lock will be suspended until it is released.
pub struct AsyncLock<T> {
    value: UnsafeCell<T>,
    locked: Cell<bool>,
    waiters: WaitList,
}

// Ensure that AsyncLock is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncLock<()>: !Send & !Sync));

impl<T> AsyncLock<T> {
    /// Creates a new `AsyncLock` containing the given value.
    pub fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
            locked: Cell::new(false),
            waiters: WaitList::new(),
        }
    }

    /// Attempts to acquire the lock without waiting.
    /// Returns None if the lock is already held by another task.
    pub fn try_lock(&self) -> Option<AsyncLockRef<'_, T>> {
        if self.locked.replace(true) {
            return None;
        }
        Some(AsyncLockRef { parent: self })
    }

    /// Attempts to acquire the lock, waiting until the deadline.
    /// Returns an error if the wait is canceled or the deadline expires.
    pub async fn lock_with_deadline(
        &self,
        deadline: Option<Instant>,
    ) -> Result<AsyncLockRef<'_, T>, TimeoutError> {
        loop {
            if let Some(guard) = self.try_lock() {
                return Ok(guard);
            }
            self.waiters
                .wait_until_with_deadline(|| !self.locked.get(), deadline)
                .await?;
        }
    }

    /// Attempts to acquire the lock, waiting for the timeout.
    /// Returns an error if the wait is canceled or the timeout expires.
    pub async fn lock_with_timeout(
        &self,
        timeout: Option<Duration>,
    ) -> Result<AsyncLockRef<'_, T>, TimeoutError> {
        let deadline = timeout.map(|timeout| crate::clock_now() + timeout);
        self.lock_with_deadline(deadline).await
    }

    /// Waits for the lock to be unlocked, then marks it locked and returns an
    /// AsyncLockRef that can be used to get mutable and immutable access to the
    /// underlying data.
    pub async fn lock(&self) -> Result<AsyncLockRef<'_, T>, CanceledError> {
        loop {
            if let Some(guard) = self.try_lock() {
                return Ok(guard);
            }
            self.waiters.wait_until(|| !self.locked.get()).await?;
        }
    }
}

impl<T: Default> Default for AsyncLock<T> {
    fn default() -> Self {
        AsyncLock::new(T::default())
    }
}

/// A guard that provides exclusive access to the data protected by an `AsyncLock`.
///
/// When this guard is dropped, the lock is released and other tasks
/// waiting on the lock may proceed.
pub struct AsyncLockRef<'a, T> {
    parent: &'a AsyncLock<T>,
}

impl<T> Deref for AsyncLockRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `parent` keeps the cell and its initialized, aligned T alive.
        // The invariant above excludes other guards. The returned reference
        // borrows `self`, preventing mutable access or release through this guard.
        unsafe { &*self.parent.value.get() }
    }
}

impl<T> DerefMut for AsyncLockRef<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `parent` keeps the initialized T in place. UnsafeCell::get
        // points to that T. No other guard can access it, and the exclusive
        // borrow of this guard prevents a second access or release for the
        // lifetime of the returned reference.
        unsafe { &mut *self.parent.value.get() }
    }
}

impl<T> Drop for AsyncLockRef<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.parent.locked.set(false);
        self.parent.waiters.wake_one();
    }
}

impl<T> Borrow<T> for AsyncLockRef<'_, T> {
    fn borrow(&self) -> &T {
        self.deref()
    }
}

impl<T> BorrowMut<T> for AsyncLockRef<'_, T> {
    fn borrow_mut(&mut self) -> &mut T {
        self.deref_mut()
    }
}

#[cfg(test)]
mod test {
    use std::{rc::Rc, time::Duration};

    use crate::{
        AsyncEvent, AsyncLock,
        operations::{self, spawn_task},
    };

    #[test]
    fn lock_aliasing_mutex_reborrows_and_forget() {
        use crate::test_support::assert_ready;
        use std::borrow::{Borrow, BorrowMut};

        let lock = AsyncLock::new(1);
        let mut guard = assert_ready(lock.lock()).unwrap();
        let value: &mut i32 = guard.borrow_mut();
        assert!(lock.try_lock().is_none());
        *value += 1;
        let shared: &i32 = guard.borrow();
        assert_eq!((*shared, *guard), (2, 2));
        drop(guard);

        let mut next = assert_ready(lock.lock_with_deadline(None)).unwrap();
        *next += 1;
        assert_eq!(*next, 3);
        std::mem::forget(next);
        assert!(lock.try_lock().is_none());
    }

    #[crate::test]
    async fn async_lock_test() {
        let l: Rc<AsyncLock<usize>> = Default::default();
        let mut l_ref = l.lock().await.unwrap();
        let task = {
            let l = l.clone();
            operations::spawn_task(async move {
                let mut l_ref = l.lock().await.unwrap();
                *l_ref += 1;
            })
        };

        for _ in 0..100 {
            operations::yield_io().await;
        }

        *l_ref = 100;
        drop(l_ref);
        task.await.unwrap();

        assert_eq!(*l.lock().await.unwrap(), 101);
    }

    #[crate::test]
    async fn waiter_can_reacquire_during_wake() {
        use std::{
            sync::Arc,
            task::{Context, Wake, Waker},
        };

        thread_local! {
            static LOCK: AsyncLock<usize> = AsyncLock::new(0);
        }
        struct Reacquire;
        impl Wake for Reacquire {
            fn wake(self: Arc<Self>) {
                LOCK.with(|lock| *lock.try_lock().unwrap() += 1);
            }
        }

        LOCK.with(|lock| {
            let guard = lock.try_lock().unwrap();
            let mut waiting = std::pin::pin!(lock.lock());
            let waker = Waker::from(Arc::new(Reacquire));
            assert!(
                waiting
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            drop(guard);
            assert_eq!(*lock.try_lock().unwrap(), 1);
        });
    }

    #[crate::test]
    async fn timed_wait_can_acquire_after_release() {
        let lock = AsyncLock::new(42);
        let guard = lock.lock().await.unwrap();
        let mut waiting = std::pin::pin!(lock.lock_with_timeout(Some(Duration::from_secs(60))));
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        drop(guard);
        assert_eq!(*waiting.await.unwrap(), 42);
    }

    #[crate::test]
    async fn async_timeout_test() {
        let l = Rc::new(AsyncLock::new(0));
        let l2 = l.clone();
        let ready = Rc::new(AsyncEvent::new());
        let ready2 = ready.clone();
        let done = Rc::new(AsyncEvent::new());
        let done2 = done.clone();
        let other = spawn_task(async move {
            let guard = l2.lock().await.unwrap();
            ready2.set();
            done2.wait().await.unwrap();
            drop(guard);
        });
        ready.wait().await.unwrap();
        let wait = l.lock_with_timeout(Some(Duration::from_millis(1))).await;
        assert!(wait.is_err());
        done.set();
        other.await.unwrap();
        let wait = l
            .lock_with_timeout(Some(Duration::from_millis(1)))
            .await
            .unwrap();
        assert_eq!(*wait, 0);
    }

    // Parallelism is at the future level, not task level, so checking
    // current task to detect recursive lock does not work in this case.
    // This test exists to verify that any future recursive lock check
    // implementation does not regress future parallelism.
    #[crate::test]
    async fn lock_from_parallel_futures() {
        let l1 = Rc::new(AsyncLock::new(0));
        let l2 = l1.clone();
        let l3 = l2.clone();
        let fut1 = async move {
            let mut guard = l1.lock().await.unwrap();
            operations::sleep(std::time::Duration::from_millis(100))
                .await
                .unwrap();
            *guard += 2;
            drop(guard);
        };
        let fut2 = async move {
            let mut guard = l2.lock().await.unwrap();
            *guard += 1;
            drop(guard);
        };
        futures::join!(fut1, fut2);
        assert_eq!(*l3.lock().await.unwrap(), 3);
    }
}
