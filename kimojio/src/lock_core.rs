// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! Shared ownership and guard lifetimes for the single-threaded locks.

use std::{
    cell::{Cell, UnsafeCell},
    ops::{Deref, DerefMut},
};

use crate::{
    CanceledError, TimeoutError,
    async_event::{IntoDeadline, WaitList},
};

// Safety invariant: zero means unclaimed, WRITER means one exclusive claim,
// and a positive count means that many shared claims. Only guards access T.
// Only try_write and try_read issue guards. Neither suspends or calls user
// code between checking and recording a claim. LockCore is !Sync, so another
// thread cannot race the transition. Waking or canceling a wait grants nothing.
//
// Guards cannot be copied or cloned. Drop releases one claim after borrows
// of the guard end. Forgetting a guard keeps its claim. Wakers can reenter,
// so neither destructor accesses T or changes ownership after releasing it.
const WRITER: isize = -1;

pub(crate) struct LockCore<T, R> {
    value: UnsafeCell<T>,
    ownership: Cell<isize>,
    writers: WaitList,
    readers: R,
}

// A mutex has no reader queue and no fallback when no writer is waiting.
pub trait ReaderQueue {
    fn wake_readers(&self);
}

impl ReaderQueue for () {
    fn wake_readers(&self) {}
}

impl ReaderQueue for WaitList {
    fn wake_readers(&self) {
        self.wake_all();
    }
}

impl<T, R: ReaderQueue> LockCore<T, R> {
    pub(crate) fn new(value: T, readers: R) -> Self {
        Self {
            value: UnsafeCell::new(value),
            ownership: Cell::new(0),
            writers: WaitList::new(),
            readers,
        }
    }

    fn can_write(&self) -> bool {
        self.ownership.get() == 0
    }

    pub(crate) fn try_write(&self) -> Option<WriteGuard<'_, T, R>> {
        if !self.can_write() {
            return None;
        }
        self.ownership.set(WRITER);
        Some(WriteGuard { core: self })
    }
}

impl<T> LockCore<T, ()> {
    pub(crate) async fn lock(&self) -> Result<WriteGuard<'_, T, ()>, CanceledError> {
        loop {
            if let Some(guard) = self.try_write() {
                return Ok(guard);
            }
            self.writers.wait_until(|| self.can_write()).await?;
        }
    }

    pub(crate) async fn lock_with_deadline(
        &self,
        deadline: impl IntoDeadline,
    ) -> Result<WriteGuard<'_, T, ()>, TimeoutError> {
        if let Some(guard) = self.try_write() {
            return Ok(guard);
        }
        let deadline = deadline.into_deadline();
        loop {
            self.writers
                .wait_until_with_deadline(|| self.can_write(), deadline)
                .await?;
            if let Some(guard) = self.try_write() {
                return Ok(guard);
            }
        }
    }
}

impl<T> LockCore<T, WaitList> {
    pub(crate) async fn lock_write(&self) -> Result<WriteGuard<'_, T, WaitList>, CanceledError> {
        loop {
            if let Some(writer) = self.try_write() {
                return Ok(writer);
            }
            // A canceled writer may have received the only notification.
            let wake_readers = scopeguard::guard((), |_| {
                if self.ownership.get() != WRITER {
                    self.readers.wake_all();
                }
            });
            self.writers.wait_until(|| self.can_write()).await?;
            scopeguard::ScopeGuard::into_inner(wake_readers);
        }
    }

    pub(crate) async fn lock_read(&self) -> Result<ReadRef<'_, T>, CanceledError> {
        loop {
            if let Some(reader) = self.try_read() {
                return Ok(reader);
            }
            self.readers
                .wait_until(|| self.ownership.get() != WRITER)
                .await?;
        }
    }

    pub(crate) fn try_read(&self) -> Option<ReadRef<'_, T>> {
        let count = self.ownership.get();
        if count == WRITER {
            return None;
        }
        // Never let the reader count wrap into an exclusive or free state.
        self.ownership
            .set(count.checked_add(1).expect("reader count overflow"));
        Some(ReadRef { core: self })
    }
}

/// Exclusive access until the guard is dropped.
pub struct WriteGuard<'a, T, R: ReaderQueue> {
    core: &'a LockCore<T, R>,
}

impl<T, R: ReaderQueue> Deref for WriteGuard<'_, T, R> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: `core` keeps the initialized, aligned T alive. WRITER excludes
        // other guards. Borrowing this guard prevents mutable access or release
        // through it while the returned reference is live.
        unsafe { &*self.core.value.get() }
    }
}

impl<T, R: ReaderQueue> DerefMut for WriteGuard<'_, T, R> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `core` keeps the initialized T in place. UnsafeCell::get
        // points to that T. WRITER excludes all other guards and `&mut self`
        // excludes other borrows or release of this guard until the result expires.
        unsafe { &mut *self.core.value.get() }
    }
}

impl<T, R: ReaderQueue> Drop for WriteGuard<'_, T, R> {
    #[inline]
    fn drop(&mut self) {
        self.core.ownership.set(0);
        if !self.core.writers.wake_one() {
            self.core.readers.wake_readers();
        }
    }
}

/// Shared access until the guard is dropped or upgraded.
pub struct ReadRef<'a, T> {
    core: &'a LockCore<T, WaitList>,
}

impl<'a, T> ReadRef<'a, T> {
    /// Releases the read lock before waiting for exclusive access.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future or returning an error releases the read lock
    /// without acquiring a write lock.
    pub async fn upgrade(self) -> Result<WriteGuard<'a, T, WaitList>, CanceledError> {
        let core = self.core;
        drop(self);
        core.lock_write().await
    }
}

impl<T> Deref for ReadRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: `core` keeps the initialized, aligned T alive. The result
        // borrows this guard, keeping its reader claim outstanding. That
        // excludes writers, and other readers only create shared references.
        unsafe { &*self.core.value.get() }
    }
}

impl<T> Drop for ReadRef<'_, T> {
    fn drop(&mut self) {
        let count = self.core.ownership.get();
        debug_assert!(count > 0);
        self.core.ownership.set(count - 1);
        if count == 1 {
            self.core.writers.wake_all();
        }
    }
}

#[cfg(test)]
mod schedule_tests;

#[cfg(test)]
mod test {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn lock_aliasing_reader_overflow_cannot_admit_a_writer() {
        let lock = LockCore::new((), WaitList::new());
        // Model the state after forgetting isize::MAX readers.
        lock.ownership.set(isize::MAX);
        assert!(catch_unwind(AssertUnwindSafe(|| lock.try_read())).is_err());
        assert!(lock.try_write().is_none());
    }
}
