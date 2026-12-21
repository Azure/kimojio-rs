// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use futures::FutureExt;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

/// For operations whose preconditions have already been met.
#[track_caller]
pub(crate) fn assert_ready<F: Future>(future: F) -> F::Output {
    future
        .now_or_never()
        .expect("operation unexpectedly blocked")
}

/// For handoffs between tasks on a running, real-time executor.
#[track_caller]
pub(crate) fn expect_progress<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let caller = std::panic::Location::caller();
    async move {
        // Poll the timer first so its wake cannot rescue a missed notification.
        let timer = crate::operations::sleep(Duration::from_secs(1));
        futures::pin_mut!(timer, future);
        match futures::future::select(timer, future).await {
            futures::future::Either::Left((result, _)) => {
                panic!("handoff at {caller} stalled (timer returned {result:?})")
            }
            futures::future::Either::Right((output, _)) => output,
        }
    }
}

#[derive(Default)]
pub(crate) struct WakeCount(pub(crate) AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) fn poll_counted<F: Future>(
    future: Pin<&mut F>,
    count: &Arc<WakeCount>,
) -> Poll<F::Output> {
    let waker = Waker::from(count.clone());
    future.poll(&mut Context::from_waker(&waker))
}
