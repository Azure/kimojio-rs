// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! A single-threaded lock for concurrent readers or one exclusive writer.

use crate::{
    CanceledError,
    async_event::WaitList,
    lock_core::{LockCore, ReadRef, WriteGuard},
};

/// Exclusive access to the data protected by an `AsyncReaderWriterLock`.
pub type WriteRef<'a, T> = WriteGuard<'a, T, WaitList>;

/// A reader-writer lock for single-threaded, multi-task environments.
///
/// Allows either multiple readers or a single writer to access the data.
/// Readers get shared immutable access, while writers get exclusive mutable access.
///
/// Wakeups favor writers. When a writer releases the lock, it wakes one waiting
/// writer if there is one. Otherwise, it wakes all waiting readers. A wakeup
/// does not reserve the lock: a new reader can acquire it before the woken writer.
pub struct AsyncReaderWriterLock<T> {
    core: LockCore<T, WaitList>,
}

// Ensure that AsyncReaderWriterLock is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncReaderWriterLock<()>: !Send & !Sync));

impl<T> AsyncReaderWriterLock<T> {
    /// Creates a new `AsyncReaderWriterLock` containing the given value.
    pub fn new(value: T) -> Self {
        Self {
            core: LockCore::new(value, WaitList::new()),
        }
    }

    /// Wait until there are no readers or writers and then return a WriteRef
    /// that will allow mutable or immutable access as long as it is live.
    pub fn lock_write(&self) -> impl Future<Output = Result<WriteRef<'_, T>, CanceledError>> {
        self.core.lock_write()
    }

    /// Waits until no writer holds the lock, then returns a `ReadRef` for shared access.
    ///
    /// Multiple readers can hold `ReadRef` simultaneously, but no writer can
    /// acquire a `WriteRef` while any `ReadRef` exists.
    pub fn lock_read(&self) -> impl Future<Output = Result<ReadRef<'_, T>, CanceledError>> {
        self.core.lock_read()
    }
}

impl<T: Default> Default for AsyncReaderWriterLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashSet,
        pin::{Pin, pin},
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
        let second = lock.core.try_read().unwrap();
        assert!(lock.core.try_write().is_none());
        assert_eq!(*shared, *second);
        drop(second);
        assert!(lock.core.try_write().is_none());
        assert_eq!(*shared, 1);

        let mut writer = assert_ready(first.upgrade()).unwrap();
        let exclusive = &mut *writer;
        assert!(lock.core.try_read().is_none());
        assert!(lock.core.try_write().is_none());
        *exclusive += 1;
        assert_eq!(*writer, 2);
        drop(writer);
        assert_eq!(*lock.core.try_read().unwrap(), 2);
    }

    #[test]
    fn lock_aliasing_forgotten_guards_keep_their_claims() {
        let lock = AsyncReaderWriterLock::new(());
        std::mem::forget(lock.core.try_read().unwrap());
        drop(lock.core.try_read().unwrap());
        assert!(lock.core.try_write().is_none());

        let lock = AsyncReaderWriterLock::new(());
        std::mem::forget(assert_ready(lock.lock_write()).unwrap());
        assert!(lock.core.try_read().is_none());
        assert!(lock.core.try_write().is_none());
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

    fn queue<F: Future>(future: F) -> (Pin<Box<F>>, Arc<WakeCount>) {
        let wakes = Arc::new(WakeCount::default());
        let mut future = Box::pin(future);
        assert!(poll_counted(future.as_mut(), &wakes).is_pending());
        (future, wakes)
    }

    #[crate::test]
    async fn dropping_waiting_writer_leaves_readers_asleep_while_write_locked() {
        let lock = AsyncReaderWriterLock::new(());
        let guard = assert_ready(lock.lock_write()).unwrap();
        let (reader, wakes) = queue(lock.lock_read());
        let (writer, _) = queue(lock.lock_write());

        drop(writer);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        drop(guard);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(assert_ready(reader).is_ok());
    }

    #[crate::test]
    async fn dropping_notified_writer_wakes_readers_even_if_another_reader_acquired() {
        let lock = AsyncReaderWriterLock::new(42);
        let guard = assert_ready(lock.lock_write()).unwrap();
        let (reader, reader_wakes) = queue(lock.lock_read());
        let (writer, writer_wakes) = queue(lock.lock_write());
        drop(guard);
        assert_eq!(writer_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(reader_wakes.0.load(Ordering::SeqCst), 0);

        let other = assert_ready(lock.lock_read()).unwrap();
        drop(writer);
        assert_eq!(reader_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(*assert_ready(reader).unwrap(), *other);
    }

    #[crate::test]
    async fn writer_and_upgrade_contend_before_queued_readers() {
        use futures::future::Either;

        for upgrade_first in [false, true] {
            let lock = AsyncReaderWriterLock::new(0);
            let reader = assert_ready(lock.lock_read()).unwrap();
            let upgrading = assert_ready(lock.lock_read()).unwrap();
            let mut writers = [
                Either::Left(lock.lock_write()),
                Either::Right(upgrading.upgrade()),
            ]
            .map(queue);
            drop(reader);

            // Both writers wake. Run each as the winner in turn.
            if upgrade_first {
                writers.reverse();
            }
            let [(first, first_wakes), (mut second, second_wakes)] = writers;
            assert_eq!(first_wakes.0.load(Ordering::SeqCst), 1);
            assert_eq!(second_wakes.0.swap(0, Ordering::SeqCst), 1);
            let mut first = assert_ready(first).unwrap();
            *first += 1;
            assert!(poll_counted(second.as_mut(), &second_wakes).is_pending());

            let readers = [queue(lock.lock_read()), queue(lock.lock_read())];
            drop(first);
            assert_eq!(second_wakes.0.load(Ordering::SeqCst), 1);
            let mut second = assert_ready(second).unwrap();
            assert_eq!(*second, 1);
            *second += 1;
            for (_, wakes) in &readers {
                assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
            }
            drop(second);

            let readers = readers.map(|(reader, wakes)| {
                assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
                assert_ready(reader).unwrap()
            });
            assert_eq!((*readers[0], *readers[1]), (2, 2));
        }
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
