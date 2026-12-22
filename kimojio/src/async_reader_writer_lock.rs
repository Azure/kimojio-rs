// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! A single-threaded lock for concurrent readers or one exclusive writer.

// Safety invariant: `Readers(n)` accounts for n unreleased read guards and
// no writer. `Writer` accounts for one unreleased write guard and no readers.
// Only these guards access the initialized T in `data`. The lock starts at
// Readers(0). Only try_read and try_write issue guards. Neither can suspend
// or invoke user code between checking ownership and recording the claim.
// The lock is !Sync, so no other thread can race either transition.
//
// Guards cannot be copied or cloned. Drop releases exactly one claim after
// borrows of that guard end, before any potentially reentrant wake. Neither
// destructor accesses T or updates ownership after release. Forgetting a
// guard keeps its claim. Upgrade drops its reader before competing to write.
// Waits, including canceled waits, never reserve ownership.

use crate::{CanceledError, async_event::WaitList};
use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};

#[derive(Clone, Copy)]
enum Ownership {
    Readers(usize),
    Writer,
}

/// A reader-writer lock for single-threaded, multi-task environments.
///
/// Allows either multiple readers or a single writer to access the data.
/// Readers get shared immutable access, while writers get exclusive mutable access.
pub struct AsyncReaderWriterLock<T> {
    data: UnsafeCell<T>,
    ownership: Cell<Ownership>,
    readers: WaitList,
    writers: WaitList,
}

// Ensure that AsyncReaderWriterLock is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncReaderWriterLock<()>: !Send & !Sync));

impl<T> AsyncReaderWriterLock<T> {
    /// Creates a new `AsyncReaderWriterLock` containing the given value.
    pub fn new(value: T) -> Self {
        Self {
            data: UnsafeCell::new(value),
            ownership: Cell::new(Ownership::Readers(0)),
            readers: WaitList::new(),
            writers: WaitList::new(),
        }
    }

    fn try_write(&self) -> Option<WriteRef<'_, T>> {
        if !matches!(self.ownership.get(), Ownership::Readers(0)) {
            return None;
        }
        self.ownership.set(Ownership::Writer);
        Some(WriteRef { parent: self })
    }

    fn try_read(&self) -> Option<ReadRef<'_, T>> {
        let Ownership::Readers(count) = self.ownership.get() else {
            return None;
        };
        // Wrapping to zero would admit a writer while readers still exist.
        self.ownership.set(Ownership::Readers(
            count.checked_add(1).expect("reader count overflow"),
        ));
        Some(ReadRef { parent: self })
    }

    /// Wait until there are no readers or writers and then return a WriteRef
    /// that will allow mutable or immutable access as long as it is live.
    pub async fn lock_write(&self) -> Result<WriteRef<'_, T>, CanceledError> {
        loop {
            if let Some(writer) = self.try_write() {
                return Ok(writer);
            }
            // A canceled writer may be the only task woken by WriteRef::drop.
            let wake_readers = scopeguard::guard((), |_| {
                if matches!(self.ownership.get(), Ownership::Readers(_)) {
                    self.readers.wake_all();
                }
            });
            self.writers
                .wait_until(|| matches!(self.ownership.get(), Ownership::Readers(0)))
                .await?;
            scopeguard::ScopeGuard::into_inner(wake_readers);
        }
    }

    /// Waits until there are no writers, then returns a `ReadRef` for shared access.
    ///
    /// Multiple readers can hold `ReadRef` simultaneously, but no writer can
    /// acquire a `WriteRef` while any `ReadRef` exists.
    pub async fn lock_read(&self) -> Result<ReadRef<'_, T>, CanceledError> {
        loop {
            if let Some(reader) = self.try_read() {
                return Ok(reader);
            }
            self.readers
                .wait_until(|| matches!(self.ownership.get(), Ownership::Readers(_)))
                .await?;
        }
    }
}

impl<T: Default> Default for AsyncReaderWriterLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

/// A guard providing exclusive write access to data protected by `AsyncReaderWriterLock`.
pub struct WriteRef<'a, T> {
    parent: &'a AsyncReaderWriterLock<T>,
}

impl<T> Deref for WriteRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `parent` keeps the cell and its initialized, aligned T alive.
        // Writer excludes every other guard. The returned reference borrows
        // this guard, so it cannot be mutably borrowed or dropped meanwhile.
        unsafe { &*self.parent.data.get() }
    }
}

impl<T> DerefMut for WriteRef<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `parent` keeps the initialized T in place. UnsafeCell::get
        // points to that T. Writer excludes all other guards and `&mut self`
        // excludes other borrows or release of this guard until the result expires.
        unsafe { &mut *self.parent.data.get() }
    }
}

impl<T> Drop for WriteRef<'_, T> {
    fn drop(&mut self) {
        let parent = self.parent;
        parent.ownership.set(Ownership::Readers(0));
        if !parent.writers.wake_one() {
            parent.readers.wake_all();
        }
    }
}

/// A guard providing shared read access to data protected by `AsyncReaderWriterLock`.
pub struct ReadRef<'a, T> {
    parent: &'a AsyncReaderWriterLock<T>,
}

impl<'a, T> ReadRef<'a, T> {
    /// Upgrades this read lock to a write lock, waiting if necessary.
    ///
    /// The read lock is released before acquiring the write lock.
    ///
    /// # Cancel safety
    ///
    /// If the future is dropped before completion or returns an error, it
    /// releases this read lock without acquiring a write lock.
    pub async fn upgrade(self) -> Result<WriteRef<'a, T>, CanceledError> {
        let parent = self.parent;
        drop(self);
        parent.lock_write().await
    }
}

impl<T> Deref for ReadRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `parent` keeps the cell and its initialized, aligned T alive.
        // The result borrows this guard, keeping its reader claim outstanding.
        // That excludes writers, and other readers only create shared references.
        unsafe { &*self.parent.data.get() }
    }
}

impl<T> Drop for ReadRef<'_, T> {
    fn drop(&mut self) {
        let parent = self.parent;
        let Ownership::Readers(count) = parent.ownership.get() else {
            unreachable!()
        };
        parent.ownership.set(Ownership::Readers(count - 1));
        if count == 1 {
            parent.writers.wake_all();
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashSet,
        pin::pin,
        rc::Rc,
        sync::{Arc, atomic::Ordering},
    };

    use crate::{
        AsyncEvent, AsyncReaderWriterLock, operations,
        test_support::{WakeCount, assert_ready, expect_progress, poll_counted},
    };

    #[test]
    fn lock_aliasing_readers_upgrade_and_writer_reborrow() {
        let lock = AsyncReaderWriterLock::new(1);
        let first = assert_ready(lock.lock_read()).unwrap();
        let shared = &*first;
        let second = lock.try_read().unwrap();
        assert!(lock.try_write().is_none());
        assert_eq!(*shared, *second);
        drop(second);
        assert!(lock.try_write().is_none());
        assert_eq!(*shared, 1);

        let mut writer = assert_ready(first.upgrade()).unwrap();
        let exclusive = &mut *writer;
        assert!(lock.try_read().is_none());
        assert!(lock.try_write().is_none());
        *exclusive += 1;
        assert_eq!(*writer, 2);
        drop(writer);
        assert_eq!(*lock.try_read().unwrap(), 2);
    }

    #[test]
    fn lock_aliasing_forgotten_guards_keep_their_claims() {
        let lock = AsyncReaderWriterLock::new(());
        std::mem::forget(lock.try_read().unwrap());
        drop(lock.try_read().unwrap());
        assert!(lock.try_write().is_none());

        let lock = AsyncReaderWriterLock::new(());
        std::mem::forget(assert_ready(lock.lock_write()).unwrap());
        assert!(lock.try_read().is_none());
        assert!(lock.try_write().is_none());
    }

    #[test]
    fn lock_aliasing_reader_overflow_cannot_admit_a_writer() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let lock = AsyncReaderWriterLock::new(());
        // Model the state after forgetting usize::MAX readers.
        lock.ownership.set(super::Ownership::Readers(usize::MAX));
        assert!(catch_unwind(AssertUnwindSafe(|| lock.try_read())).is_err());
        assert!(lock.try_write().is_none());
    }

    #[crate::test]
    async fn last_reader_wakes_writer() {
        let lock = AsyncReaderWriterLock::new(0);
        let reader = assert_ready(lock.lock_read()).unwrap();
        let wakes = Arc::new(WakeCount::default());
        let mut writer = pin!(lock.lock_write());
        assert!(poll_counted(writer.as_mut(), &wakes).is_pending());

        let nested = assert_ready(lock.lock_read()).unwrap();
        assert_eq!(*nested, 0);
        drop(nested);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(*reader, 0);
        drop(reader);

        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        *assert_ready(writer).unwrap() = 5;
        assert_eq!(*assert_ready(lock.lock_read()).unwrap(), 5);
    }

    #[crate::test]
    async fn writer_release_wakes_all_readers() {
        let lock = AsyncReaderWriterLock::new(0);
        let mut writer = assert_ready(lock.lock_write()).unwrap();
        let readers = [(); 4].map(|_| {
            let wakes = Arc::new(WakeCount::default());
            let mut reader = Box::pin(lock.lock_read());
            assert!(poll_counted(reader.as_mut(), &wakes).is_pending());
            (reader, wakes)
        });
        *writer = 5;
        drop(writer);

        for (_, wakes) in &readers {
            assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        }
        for (reader, _) in readers {
            assert_eq!(*assert_ready(reader).unwrap(), 5);
        }
    }

    #[crate::test]
    async fn writer_release_wakes_next_writer() {
        let lock = AsyncReaderWriterLock::<i32>::default();
        let mut writer = assert_ready(lock.lock_write()).unwrap();
        let wakes = Arc::new(WakeCount::default());
        let mut next = pin!(lock.lock_write());
        assert!(poll_counted(next.as_mut(), &wakes).is_pending());
        *writer = 4;
        drop(writer);

        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        let mut next = assert_ready(next).unwrap();
        assert_eq!(*next, 4);
        *next = 5;
        drop(next);
        assert_eq!(*assert_ready(lock.lock_read()).unwrap(), 5);
    }

    #[crate::test]
    async fn notified_writer_rechecks_ownership_after_another_reader_acquires() {
        let lock = AsyncReaderWriterLock::new(0);
        let first = assert_ready(lock.lock_write()).unwrap();
        let wakes = Arc::new(WakeCount::default());
        let mut writer = pin!(lock.lock_write());
        assert!(poll_counted(writer.as_mut(), &wakes).is_pending());
        drop(first);
        assert_eq!(wakes.0.swap(0, Ordering::SeqCst), 1);

        let reader = assert_ready(lock.lock_read()).unwrap();
        assert!(poll_counted(writer.as_mut(), &wakes).is_pending());
        drop(reader);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(assert_ready(writer).is_ok());
    }

    #[crate::test]
    async fn simple_upgrade() {
        let lock = AsyncReaderWriterLock::new(0);
        let read = assert_ready(lock.lock_read()).unwrap();
        let mut write = assert_ready(read.upgrade()).unwrap();
        *write = 5;
        drop(write);

        assert_eq!(*assert_ready(lock.lock_read()).unwrap(), 5);
    }

    #[crate::test]
    async fn drop_unpolled_upgrade() {
        let lock = AsyncReaderWriterLock::new(0);
        let reader = assert_ready(lock.lock_read()).unwrap();

        drop(reader.upgrade());

        assert!(assert_ready(lock.lock_write()).is_ok());
    }

    #[crate::test]
    async fn drop_pending_upgrade_preserves_other_reader() {
        let lock = AsyncReaderWriterLock::new(0);
        let reader = assert_ready(lock.lock_read()).unwrap();
        let upgrading = assert_ready(lock.lock_read()).unwrap();
        let canceled = Arc::new(WakeCount::default());
        {
            let mut upgrade = pin!(upgrading.upgrade());
            assert!(poll_counted(upgrade.as_mut(), &canceled).is_pending());
        }

        let wakes = Arc::new(WakeCount::default());
        let mut writer = pin!(lock.lock_write());
        assert!(poll_counted(writer.as_mut(), &wakes).is_pending());
        assert_eq!(*reader, 0);

        drop(reader);
        assert_eq!(canceled.0.load(Ordering::SeqCst), 0);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        *assert_ready(writer).unwrap() = 5;
        assert_eq!(*assert_ready(lock.lock_read()).unwrap(), 5);
    }

    #[crate::test]
    async fn drop_pending_upgrade_after_last_reader() {
        let lock = AsyncReaderWriterLock::new(0);
        let reader = assert_ready(lock.lock_read()).unwrap();
        let upgrading = assert_ready(lock.lock_read()).unwrap();
        let wakes = Arc::new(WakeCount::default());
        {
            let mut upgrade = pin!(upgrading.upgrade());
            assert!(poll_counted(upgrade.as_mut(), &wakes).is_pending());
            drop(reader);
            assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        }

        assert!(assert_ready(lock.lock_write()).is_ok());
    }

    #[crate::test]
    async fn canceled_upgrade_preserves_other_reader() {
        let lock = AsyncReaderWriterLock::new(0);
        let reader = assert_ready(lock.lock_read()).unwrap();
        let upgrading = assert_ready(lock.lock_read()).unwrap();
        operations::io_scope(async || {
            let mut upgrade = pin!(upgrading.upgrade());
            assert!(futures::poll!(upgrade.as_mut()).is_pending());
            operations::io_scope_cancel();
            assert!(matches!(
                assert_ready(upgrade),
                Err(crate::CanceledError {})
            ));
        })
        .await;

        let wakes = Arc::new(WakeCount::default());
        let mut writer = pin!(lock.lock_write());
        assert!(poll_counted(writer.as_mut(), &wakes).is_pending());
        assert_eq!(*reader, 0);

        drop(reader);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(assert_ready(writer).is_ok());
    }

    #[crate::test]
    async fn many_readers_can_upgrade() {
        let lock = Rc::new(AsyncReaderWriterLock::new(HashSet::new()));
        let mut readies = Vec::new();
        let proceed = Rc::new(AsyncEvent::new());
        let mut indices = HashSet::new();

        let mut tasks = Vec::new();
        for index in 0..10 {
            indices.insert(index);
            let lock = lock.clone();
            let ready = Rc::new(AsyncEvent::new());
            readies.push(ready.clone());
            let proceed = proceed.clone();
            tasks.push(operations::spawn_task(async move {
                let reader = assert_ready(lock.lock_read()).unwrap();
                ready.set();
                expect_progress(proceed.wait()).await.unwrap();
                let mut writer = expect_progress(reader.upgrade()).await.unwrap();
                writer.insert(index);
            }));
        }

        for r in readies {
            expect_progress(r.wait()).await.unwrap();
        }
        proceed.set();
        for task in tasks {
            expect_progress(task).await.unwrap();
        }
        let results = assert_ready(lock.lock_read()).unwrap();
        assert_eq!(&*results, &indices);
    }
}
