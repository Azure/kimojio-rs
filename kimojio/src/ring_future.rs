// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//! RingFuture implements a Future that is completed
//! via I/O URing .
//!
//! It is generic on the return type via the `MakeResult` trait
//! and a closure that creates the `Entry` which corresponds to
//! the I/O URing SQE.
//!
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use rustix::fd::FromRawFd;
use rustix::io_uring::io_uring_user_data;
use rustix_uring::opcode;
use rustix_uring::squeue::Flags;
use rustix_uring::types::Timespec;

use crate::io_type::IOType;
use crate::operations::IsIoPoll;
use crate::runtime::submit_and_complete_io;
use crate::tracing::Events;
use crate::{CompletionResources, CompletionState, Errno, MutInPlaceCell};
pub use rustix::fd::OwnedFd;

use crate::Completion;
use crate::task::TaskState;

#[cfg(feature = "io_uring_cmd")]
use rustix_uring::squeue::Entry128 as SQE;

#[cfg(not(feature = "io_uring_cmd"))]
use rustix_uring::squeue::Entry as SQE;

// Future representing operations which return either 0 or an error value.
// Underlying result type is Result<()> which will contain () or the error
// if the operation failed
pub type UnitFuture<'a> = RingFuture<'a, (), ResultToUnit>;

// Future for operations which return zero or positive on success,
// and a negative value on error.
pub type UsizeFuture<'a> = RingFuture<'a, usize, ResultToUsize>;

// Future for operations which return a zero or positive file descriptor
// on success and negative value on error.
pub type OwnedFdFuture<'a> = RingFuture<'a, OwnedFd, ResultToOwnedFd>;

#[cfg(feature = "io_uring_cmd")]
pub type UringCmdFuture<'a> = RingFuture<'a, [u64; 2], ResultToCqe>;

pub trait MakeResult<T: Unpin>: Unpin {
    fn make_success(value: u32, cqe: &[u64; 2]) -> T;
}

pub struct RingFuture<'a, T: Unpin, C: MakeResult<T>> {
    handle: Option<Rc<Completion>>,
    _marker: std::marker::PhantomData<(&'a (), T, C)>,
}

impl<'a, T: Unpin, C: MakeResult<T>> RingFuture<'a, T, C> {
    pub(crate) fn new<Entry: Into<SQE>>(
        entry: Entry,
        fd: i32,
        timeout: Option<Duration>,
        io_type: IOType,
    ) -> Self {
        Self::with_polled(
            entry.into(),
            fd,
            timeout,
            io_type,
            false,
            CompletionResources::None,
        )
    }

    pub(crate) fn with_polled<Entry: Into<SQE>>(
        entry: Entry,
        fd: i32,
        timeout: Option<Duration>,
        io_type: IOType,
        iopoll: bool,
        owned_resources: CompletionResources,
    ) -> Self {
        let entry = Some(entry.into());
        let mut task_state = TaskState::get();
        let task = task_state.current_task.as_ref().unwrap().clone();
        let tag = task_state.get_next_tag();

        let timespec = timeout.map(|timeout| {
            Timespec::new()
                .nsec(timeout.subsec_nanos())
                .sec(timeout.as_secs())
        });

        let handle = task_state.new_completion(Completion {
            state: MutInPlaceCell::new(CompletionState::Idle {
                entry,
                timespec: timespec.is_some(),
            }),
            owned_resources,
            timespec: timespec.unwrap_or_default(),
            tag,
            task_index: task.task_index,
            iopoll,
        });

        task.register_io(&handle);

        let activity_id = task.activity_id.get();
        task_state.write_event(
            task.task_index,
            Events::IoStart {
                io_type,
                tag,
                fd,
                activity_id,
            },
        );

        Self {
            handle: Some(handle),
            _marker: std::marker::PhantomData,
        }
    }

    pub fn cancel(&self) {
        if let Some(handle) = self.handle.as_ref() {
            let mut task_state = TaskState::get();
            handle.cancel(&mut task_state)
        }
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> IsIoPoll for RingFuture<'a, T, C> {
    fn is_io_poll(&self) -> bool {
        if let Some(completion) = self.handle.as_ref() {
            completion.iopoll
        } else {
            false
        }
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> Future for RingFuture<'a, T, C> {
    type Output = Result<T, Errno>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        #[cfg(feature = "fault_injection")]
        {
            let mut task_state = TaskState::get();
            if let Some((count, fault)) = &mut task_state.fault {
                if *count > 0 {
                    *count -= 1;
                } else {
                    let fault = *fault;
                    task_state.fault = None;
                    return Poll::Ready(Err(fault));
                }
            }
        }

        let handle_ref = &mut self.get_mut().handle;
        let completion = handle_ref
            .as_ref()
            .expect("It is illegal to poll a completed future");

        // Cloning a custom waker can panic or drive completions. Do it before
        // submission, outside both borrows, then inspect the state again.
        let needs_waker = completion.state.use_mut(|state| match state {
            CompletionState::Idle { .. } => true,
            CompletionState::Submitted { waker, .. } => !waker.will_wake(cx.waker()),
            _ => false,
        });
        let mut replacement = needs_waker.then(|| {
            let task = TaskState::get().get_current_task();
            crate::task_ref::Waiter::new(&task, cx.waker())
        });
        let mut task_state = TaskState::get();
        let task_state_ref = &mut *task_state;
        let task = &task_state_ref.current_task;
        let task = task.as_ref().unwrap();
        let stats = &task_state_ref.stats;
        let trace_buffer = &task_state_ref.trace_buffer;
        let ring = &mut task_state_ref.ring;
        let ring_poll = &mut task_state_ref.ring_poll;
        let tag = completion.tag;
        let result = completion.state.use_mut(|state| match state {
            CompletionState::Idle { entry, timespec } => {
                let activity_id = task.activity_id.get();
                // Check before submission, but leave ownership outside both
                // borrows so a submission panic can safely drop the waker.
                assert!(
                    replacement.is_some(),
                    "an idle completion requires a prepared waker"
                );
                let iopoll = completion.iopoll;
                let (flags, entry_count) = if *timespec {
                    (Flags::IO_LINK, 2)
                } else {
                    (Flags::empty(), 1)
                };

                // this clone will be undone when the CQE is processed and Rc::from_raw is called
                let pool_handle_raw_ptr = Rc::into_raw(completion.clone()) as *mut std::ffi::c_void;
                let user_data = io_uring_user_data::from_ptr(pool_handle_raw_ptr);

                let entries = [
                    #[allow(clippy::useless_conversion)]
                    entry
                        .take()
                        .unwrap()
                        .user_data(user_data)
                        .flags(flags)
                        .into(),
                    // We provide a pointer to the timespec in the Completion,
                    // because this always live longer than the pending I/O.
                    #[allow(clippy::useless_conversion)]
                    opcode::LinkTimeout::new(&completion.timespec)
                        .build()
                        // This conversion is for Entry128 when nvme_passthrue is enabled.
                        .into(),
                ];

                if !iopoll {
                    ring.submit(&entries[0..entry_count]);
                    stats.increment_in_flight_io(entry_count as u64)
                } else {
                    ring_poll.submit(&entries[0..entry_count]);
                    stats.increment_in_flight_io_poll(entry_count as u64)
                };

                *state = CompletionState::Submitted {
                    waker: replacement.take().expect("checked before submission"),
                    activity_id,
                    tag,
                    canceled: false,
                };
                Poll::Pending
            }
            CompletionState::Submitted { waker, .. } => {
                if let Some(new) = &mut replacement {
                    std::mem::swap(waker, new);
                }
                Poll::Pending
            }
            CompletionState::Completed {
                result,
                #[cfg(feature = "io_uring_cmd")]
                big_cqe,
            } => {
                let result = *result;
                completion.finish_close(result);

                #[cfg(not(feature = "io_uring_cmd"))]
                let big_cqe = &[0u64; 2];

                let result = match result {
                    Ok(value) => Ok(C::make_success(value, big_cqe)),
                    Err(code) => {
                        trace_buffer.write_event(
                            Some(task.task_index),
                            Events::IoError {
                                tag,
                                error: code.raw_os_error(),
                                activity_id: task.activity_id.get(),
                            },
                        );
                        Err(code)
                    }
                };
                *state = CompletionState::Terminated;
                Poll::Ready(result)
            }
            CompletionState::Terminated => {
                panic!("RingFuture polled after already returning a result.")
            }
        });

        if matches!(result, Poll::Ready(_)) {
            let completion = handle_ref.take().unwrap();
            task_state.return_completion(completion);
        }
        drop(task_state);
        drop(replacement);
        result
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> Drop for RingFuture<'a, T, C> {
    fn drop(&mut self) {
        if let Some(completion) = &self.handle {
            // We got a pending_pool_handle. That means we are being dropped and the I/O
            // has not completed yet. Since no-one will see the result of the I/O, cancel
            // it immediately.
            let mut task_state = TaskState::get();
            completion.cancel(&mut task_state);

            // Owned buffers can outlive the future through Rc<Completion>.
            // Descriptor ownership still requires the actual completion result.

            // However, if CompletionResources is None, then this request might have borrowed
            // resources, and we need to block until the I/O is complete.  Otherwise the kernel
            // might try and read and write to the memory for this request and after this drop
            // there is no guarantee it is still valid. We need to wait for the I/O to complete
            // before we return from the drop call.

            // TODO: when AsyncDrop lands in stable, we should see if we can make use of that to
            // improve this code to allow other tasks to continue while waiting for the cancelation.
            fn pending_io_with_borrowed_resources<T>(
                state: &MutInPlaceCell<CompletionState>,
                owned_resources: &CompletionResources,
            ) -> bool {
                state.use_mut(|state| {
                    match state {
                        // The I/O has been submitted to the kernel but is not yet complete, not safe
                        // unless we own the resources and thus control their lifetime
                        CompletionState::Submitted { .. } => {
                            std::mem::needs_drop::<T>() || matches!(
                                owned_resources,
                                CompletionResources::None | CompletionResources::CloseFd(_)
                            )
                        },
                        // in Idle, we didn't submit the I/O yet so we are safe
                        CompletionState::Idle { .. } |
                        // Completed and Terminated, the I/O is complete so we are safe
                        CompletionState::Completed { .. } |
                        CompletionState::Terminated => false,
                    }
                })
            }

            if pending_io_with_borrowed_resources::<T>(
                &completion.state,
                &completion.owned_resources,
            ) {
                if let Some(current_task) = &task_state.current_task {
                    task_state.write_event(
                        current_task.task_index,
                        Events::FutureCanceled {
                            activity_id: current_task.activity_id.get(),
                        },
                    );
                }

                while pending_io_with_borrowed_resources::<T>(
                    &completion.state,
                    &completion.owned_resources,
                ) {
                    let iopoll = completion.iopoll;
                    task_state = submit_and_complete_io(task_state, false, iopoll);
                }
            }

            let abandoned = completion.state.use_mut(|state| {
                if let CompletionState::Completed {
                    result,
                    #[cfg(feature = "io_uring_cmd")]
                    big_cqe,
                } = state
                {
                    completion.finish_close(*result);
                    #[cfg(not(feature = "io_uring_cmd"))]
                    let big_cqe = &[0; 2];
                    let result = result.map(|value| C::make_success(value, big_cqe));
                    *state = CompletionState::Terminated;
                    Some(result)
                } else {
                    None
                }
            });
            drop(task_state);
            drop(abandoned);
        }
    }
}

impl<'a, T: Unpin, C: MakeResult<T>> futures::future::FusedFuture for RingFuture<'a, T, C> {
    fn is_terminated(&self) -> bool {
        if let Some(completion) = self.handle.as_ref() {
            completion
                .state
                .use_mut(|state| matches!(state, CompletionState::Terminated))
        } else {
            true
        }
    }
}

pub struct ResultToUnit {}

impl MakeResult<()> for ResultToUnit {
    fn make_success(_value: u32, _cqe: &[u64; 2]) {}
}

pub struct ResultToUsize {}

impl MakeResult<usize> for ResultToUsize {
    fn make_success(value: u32, _cqe: &[u64; 2]) -> usize {
        value as usize
    }
}

pub struct ResultToOwnedFd {}

impl MakeResult<OwnedFd> for ResultToOwnedFd {
    fn make_success(value: u32, _cqe: &[u64; 2]) -> OwnedFd {
        // SAFETY: origination of actual file descriptor. For safe usage
        // it is required that FdFuture only be initialized with an entry
        // top that returns a file descriptor in its result.
        unsafe { OwnedFd::from_raw_fd(value as i32) }
    }
}

#[cfg(feature = "io_uring_cmd")]
pub struct ResultToCqe {}

#[cfg(feature = "io_uring_cmd")]
impl MakeResult<[u64; 2]> for ResultToCqe {
    fn make_success(_value: u32, cqe: &[u64; 2]) -> [u64; 2] {
        *cqe
    }
}

#[cfg(test)]
mod test {
    use crate::{AsyncEvent, Errno, OwnedFd, operations};
    use std::rc::Rc;
    use std::task::{Context, RawWaker, RawWakerVTable, Waker};

    #[crate::test]
    async fn waker_clone_panic_leaves_io_unsubmitted() {
        use futures::FutureExt;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        static PANIC: RawWakerVTable =
            RawWakerVTable::new(|_| panic!("clone failed"), |_| {}, |_| {}, |_| {});
        // SAFETY: The callbacks ignore the data pointer and own no resources.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &PANIC)) };
        let mut io = operations::nop();
        let before = crate::task::TaskState::get().stats.in_flight_io.get();
        let result = catch_unwind(AssertUnwindSafe(|| {
            io.poll_unpin(&mut Context::from_waker(&waker))
        }));
        assert!(result.is_err());
        assert_eq!(
            crate::task::TaskState::get().stats.in_flight_io.get(),
            before
        );
        io.await.unwrap();
    }

    #[crate::test]
    async fn io_waker_callbacks_can_reenter_task_state() {
        use futures::FutureExt;

        fn reenter(_: *const ()) {
            drop(crate::task::TaskState::get());
        }
        static REENTER: RawWakerVTable = RawWakerVTable::new(
            |data| {
                reenter(data);
                RawWaker::new(data, &REENTER)
            },
            reenter,
            reenter,
            reenter,
        );
        // SAFETY: The callbacks use only thread-local state and ignore the pointer.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &REENTER)) };
        let mut io = operations::nop();
        for w in [&waker, Waker::noop(), &waker] {
            assert!(io.poll_unpin(&mut Context::from_waker(w)).is_pending());
        }
        assert_eq!(completion_result(&io).await, Ok(0));
        io.await.unwrap();
    }

    async fn completion_result<T: Unpin, C: super::MakeResult<T>>(
        future: &super::RingFuture<'_, T, C>,
    ) -> Result<u32, crate::Errno> {
        for _ in 0..1000 {
            operations::nop().await.unwrap();
            if let Some(result) = future.handle.as_ref().unwrap().state.use_mut(|state| {
                if let crate::CompletionState::Completed { result, .. } = state {
                    Some(*result)
                } else {
                    None
                }
            }) {
                return result;
            }
        }
        panic!("I/O did not complete");
    }

    #[crate::test]
    async fn detached_pending_io_is_canceled() {
        use crate::CompletionState;
        use futures::future::{ready, select};

        let (fd, _peer) = crate::pipe::bipipe();
        let (started, setup) = futures::channel::oneshot::channel();
        let read = async move {
            let mut buf = [0; 1];
            let mut io = operations::read(&fd, &mut buf);
            let pending = futures::poll!(&mut io).is_pending();
            let _ = started.send((pending, io.handle.clone()));
            if pending {
                io.await.unwrap();
            }
        };
        // The ready branch wins and returns the pending read as part of the task result.
        drop(operations::spawn_task(select(Box::pin(read), ready(()))));
        let (pending, completion) = setup.await.unwrap();
        assert!(pending);
        let completion = completion.unwrap();
        completion.state.use_mut(|state| {
            assert!(matches!(state, CompletionState::Terminated));
        });
    }

    #[cfg(feature = "virtual-clock")]
    #[test]
    fn shutdown_cancels_pending_io_held_by_idle_callback() {
        let (fd, _peer) = crate::pipe::bipipe();
        let completion = crate::run(0, async move {
            let (started, setup) = futures::channel::oneshot::channel();
            let read = async move {
                let mut buf = [0; 1];
                let mut io = operations::read(&fd, &mut buf);
                assert!(futures::poll!(&mut io).is_pending());
                assert!(started.send(io.handle.clone().unwrap()).is_ok());
                io.await
            };
            let task = operations::spawn_task(futures::future::select(
                Box::pin(read),
                std::future::ready(()),
            ));
            task.wait().await.unwrap();
            operations::virtual_clock_enable(true);
            operations::virtual_clock_set_idle_advance(move |_, _| {
                let _ = &task;
                None
            });
            setup.await.unwrap()
        })
        .unwrap()
        .unwrap();
        completion.state.use_mut(|state| {
            assert!(matches!(state, crate::CompletionState::Terminated));
        });
    }

    #[crate::test]
    async fn unpolled_close_releases_descriptor() {
        let (fd, peer) = crate::pipe::bipipe();
        drop(operations::close(fd));
        assert_eq!(
            rustix::net::recv(&peer, &mut [0; 1], rustix::net::RecvFlags::DONTWAIT),
            Ok((0, 0))
        );
    }

    #[crate::test]
    async fn canceled_close_releases_descriptor() {
        let (fd, peer) = crate::pipe::bipipe();
        let close = operations::close(fd);
        close.cancel();
        assert_eq!(close.await, Err(Errno::CANCELED));
        assert_eq!(
            rustix::net::recv(&peer, &mut [0; 1], rustix::net::RecvFlags::DONTWAIT),
            Ok((0, 0))
        );

        let (fd, peer) = crate::pipe::bipipe();
        {
            let mut close = std::pin::pin!(operations::close(fd));
            assert!(futures::poll!(close.as_mut()).is_pending());
        }
        assert_eq!(
            rustix::net::recv(&peer, &mut [0; 1], rustix::net::RecvFlags::DONTWAIT),
            Ok((0, 0))
        );
    }

    #[crate::test]
    async fn completed_close_does_not_close_reused_number() {
        use std::os::fd::AsRawFd;
        let (fd, peer) = crate::pipe::bipipe();
        // Avoid ordinary descriptor allocations without exceeding the soft limit.
        let min_fd = rustix::process::getrlimit(rustix::process::Resource::Nofile)
            .current
            .map_or(10000, |limit| {
                i32::try_from((limit / 2).min(10000)).unwrap()
            });
        let fd = rustix::io::fcntl_dupfd_cloexec(&fd, min_fd).unwrap();
        let raw = fd.as_raw_fd();
        let mut close = Box::pin(operations::close(fd));
        assert!(futures::poll!(close.as_mut()).is_pending());
        assert_eq!(completion_result(&close).await, Ok(0));
        let replacement = rustix::io::fcntl_dupfd_cloexec(&peer, raw).unwrap();
        assert_eq!(replacement.as_raw_fd(), raw);
        drop(close);
        assert!(rustix::io::fcntl_getfd(&replacement).is_ok());
    }

    #[crate::test]
    async fn dropped_open_reclaims_unconsumed_result() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = std::ffi::CString::new(file.path().as_os_str().as_encoded_bytes()).unwrap();
        operations::io_scope(async || {
            let mut open = Box::pin(operations::open(
                &path,
                rustix::fs::OFlags::RDONLY,
                rustix::fs::Mode::empty(),
            ));
            assert!(futures::poll!(open.as_mut()).is_pending());
            let raw = completion_result(&open).await.unwrap();
            let link = format!("/proc/self/fd/{raw}");
            assert_eq!(std::fs::read_link(&link).unwrap(), file.path());
            drop(open);
            assert_ne!(std::fs::read_link(&link).ok().as_deref(), Some(file.path()));
        })
        .await;
    }

    #[crate::test]
    async fn dropped_accept_reclaims_unconsumed_result() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        let mut accept = Box::pin(operations::accept(&listener));
        assert!(futures::poll!(accept.as_mut()).is_pending());
        completion_result(&accept).await.unwrap();
        drop(accept);
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    }

    #[crate::test]
    async fn dropped_descriptor_future_drains_owned_resources() {
        let path = Box::new(std::ffi::CString::new("/dev/null").unwrap());
        let entry = rustix_uring::opcode::OpenAt::new(
            rustix_uring::types::Fd(libc::AT_FDCWD),
            path.as_ptr(),
        )
        .flags(rustix::fs::OFlags::RDONLY)
        .build();
        let mut open = Box::pin(super::OwnedFdFuture::with_polled(
            entry,
            -1,
            None,
            crate::io_type::IOType::Open,
            false,
            crate::CompletionResources::Box(path),
        ));
        let completion = open.handle.as_ref().unwrap().clone();
        assert!(futures::poll!(open.as_mut()).is_pending());
        drop(open);
        assert!(
            completion
                .state
                .use_mut(|state| matches!(state, crate::CompletionState::Terminated))
        );
    }

    #[crate::test]
    async fn consumed_descriptor_result_remains_owned_by_caller() {
        let fd = operations::open(
            c"/dev/null",
            rustix::fs::OFlags::RDONLY,
            rustix::fs::Mode::empty(),
        )
        .await
        .unwrap();
        assert!(rustix::io::fcntl_getfd(&fd).is_ok());
        operations::close(fd).await.unwrap();
    }

    #[crate::test]
    async fn select_test() {
        use futures::select;
        let mut f1 = crate::operations::yield_io();
        let mut f2 = crate::operations::yield_io();
        let mut f3 = crate::operations::yield_io();
        let mut sum = 0;
        loop {
            sum += select! {
                _ = f1 => 1,
                _ = f2 => 2,
                _ = f3 => 4,
                complete => break,
            };
        }
        assert_eq!(7, sum);
    }

    #[crate::test]
    async fn sleep_test() {
        crate::operations::sleep(std::time::Duration::from_secs(0))
            .await
            .unwrap()
    }

    struct TestFuture {
        fd: OwnedFd,
        buf: [u8; 1],
    }

    impl TestFuture {
        async fn read(&mut self) -> Result<usize, Errno> {
            operations::read(&self.fd, &mut self.buf).await
        }
    }

    #[crate::test]
    async fn complete_future_on_different_task_test() {
        use futures::{FutureExt, select};
        let (pipe1, pipe2) = crate::pipe::bipipe();

        let mut fut1 = Box::pin(
            async move {
                let mut test = TestFuture {
                    fd: pipe1,
                    buf: [0; 1],
                };
                test.read().await
            }
            .fuse(),
        );

        let fut2 = Box::pin(crate::operations::nop());

        // this will poll fut1 but complete fut2
        let _ignored = select! {
            _a = fut1 => 1,
            _b = fut2.fuse() => 2,
        };

        // now transfer fut1 into a task to complete it for real.
        let mut task = {
            let ready = Rc::new(AsyncEvent::new());
            let ready_copy = ready.clone();
            let task = operations::spawn_task(async move {
                ready.set();
                let result = fut1.await.unwrap();
                assert_eq!(result, 1, "expected to read 1 byte");
            });
            ready_copy.wait().await.unwrap();
            task
        };

        operations::write(&pipe2, b"1").await.unwrap();

        let joined = select! {
            _ = task => true,
            _ = operations::sleep(std::time::Duration::from_secs(5)).fuse() => false,
        };

        assert!(joined);
    }

    #[crate::test]
    async fn futures_unordered_test() {
        use futures::stream::FuturesUnordered;
        use futures::stream::StreamExt;
        let mut futures = FuturesUnordered::new();
        futures.push(crate::operations::nop());
        futures.push(crate::operations::nop());
        StreamExt::next(&mut futures).await.unwrap().unwrap();
        StreamExt::next(&mut futures).await.unwrap().unwrap();
        assert!(StreamExt::next(&mut futures).await.is_none());
    }

    #[crate::test]
    async fn futures_unordered_event_test() {
        use futures::stream::FuturesUnordered;
        use futures::stream::StreamExt;
        let event = Rc::new(AsyncEvent::new());
        let mut futures = FuturesUnordered::new();
        futures.push(event.wait());
        let task = {
            let event = event.clone();
            operations::spawn_task(async move {
                event.set();
            })
        };
        StreamExt::next(&mut futures).await.unwrap().unwrap();
        assert!(StreamExt::next(&mut futures).await.is_none());
        task.await.unwrap();
    }

    struct WakerFuture;
    impl std::future::Future for WakerFuture {
        type Output = ();

        fn poll(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            cx.waker().wake_by_ref();
            std::task::Poll::Ready(())
        }
    }

    #[crate::test]
    async fn schedule_completed_test() {
        // This will schedule this task without suspending.  We then
        // immediatley complete this task by returning resulting in this
        // task being schedule but in the Complete state.
        WakerFuture.await;
    }
}
