// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! AsyncSemaphore is a counter representing "tokens" you can acquire. If the
//! count is zero you have to wait.  AsyncSemaphore is not scoped based as it is
//! intended for more complex scenarios. You have to be careful to acquire and
//! releas when appropriate. Unlike for locks, acquire and release do not
//! necessarily need to be balanced depending on your use case.
//!
//! If you need balanced access to resources protected by scopes, use AsyncLock
//! or AsyncReaderWriterLock.
//!
//! # Usage
//!
//! ```
//! async fn semaphore_example() {
//!     let tokens = std::rc::Rc::new(kimojio::AsyncSemaphore::new(3));
//!     tokens.acquire().await;
//!     tokens.release();
//! }
//! ```
//!
use crate::{CanceledError, async_event::AsyncEvent};
use std::cell::Cell;

/// A counting semaphore for limiting concurrent access to resources.
///
/// `AsyncSemaphore` manages a count of available tokens. Tasks can acquire
/// tokens (decrementing the count) and release them (incrementing the count).
/// If no tokens are available, acquiring tasks will be suspended until
/// tokens are released.
pub struct AsyncSemaphore {
    tokens: Cell<usize>,
    available: AsyncEvent,
}

// Ensure that AsyncSemaphore is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncSemaphore: !Send & !Sync));

impl AsyncSemaphore {
    /// Creates a new `AsyncSemaphore` with the specified number of initial tokens.
    pub fn new(initial_count: usize) -> Self {
        let available = AsyncEvent::new();
        if initial_count > 0 {
            available.set();
        }
        Self {
            tokens: Cell::new(initial_count),
            available,
        }
    }

    /// Wait until at least one token is available and then grab it by
    /// decreasing token count by one.
    pub async fn acquire(&self) -> Result<(), CanceledError> {
        while self.tokens.get() == 0 {
            self.available.wait().await?;
        }
        let count = self.tokens.get() - 1;
        self.tokens.set(count);
        if count == 0 {
            self.available.reset();
        }
        Ok(())
    }

    /// Releases a token back to the semaphore, waking one waiting task if any.
    ///
    /// # Panics
    ///
    /// Panics if the semaphore already has `usize::MAX` tokens.
    pub fn release(&self) {
        let count = self
            .tokens
            .get()
            .checked_add(1)
            .expect("semaphore token count overflow");
        self.tokens.set(count);
        self.available.set_wake_one();
    }
}

#[cfg(test)]
mod test {
    use std::{cell::Cell, rc::Rc};

    use crate::{AsyncEvent, AsyncSemaphore, operations, run_test};

    #[crate::test]
    async fn last_permit_blocks_until_release() {
        let semaphore = AsyncSemaphore::new(1);
        semaphore.acquire().await.unwrap();
        let mut waiting = std::pin::pin!(semaphore.acquire());
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        semaphore.release();
        assert_eq!(futures::poll!(waiting), std::task::Poll::Ready(Ok(())));
    }

    #[test]
    #[should_panic(expected = "semaphore token count overflow")]
    fn release_cannot_wrap_the_count_to_zero() {
        AsyncSemaphore::new(usize::MAX).release();
    }

    #[test]
    fn semaphore_test() {
        run_test("semaphore_test", async {
            let semaphore = Rc::new(AsyncSemaphore::new(3));
            let counter = Rc::new(Cell::new(0i32));

            let mut tasks = Vec::new();
            for _ in 0..4 {
                let semaphore = semaphore.clone();
                let counter = counter.clone();
                let started = Rc::new(AsyncEvent::new());
                let started_copy = started.clone();
                tasks.push(operations::spawn_task(async move {
                    started_copy.set();
                    semaphore.acquire().await.unwrap();
                    counter.set(counter.get() + 1);
                }));

                started.wait().await.unwrap();
            }

            assert_eq!(counter.get(), 3);
            semaphore.release();

            for task in tasks {
                task.await.unwrap();
            }

            assert_eq!(counter.get(), 4);
        })
    }
}
