// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    panic::{AssertUnwindSafe, resume_unwind},
    sync::{Arc, Mutex, Weak},
};

use futures::{
    FutureExt, SinkExt, StreamExt,
    channel::{mpsc, oneshot},
    future::{Either, select},
};

use crate::{Errno, operations, task::TaskState};

// Only the factory crosses threads. The future it starts can own local state.
type Job = Box<dyn FnOnce() + Send>;
type Reply<R> = oneshot::Sender<std::thread::Result<R>>;

pub(crate) struct Inbox {
    sender: Arc<mpsc::Sender<Job>>,
    receiver: mpsc::Receiver<Job>,
}

impl Inbox {
    pub(crate) fn new() -> Self {
        // futures mpsc reserves one slot per sender. Each client keeps one
        // sender across calls, so no additional shared buffer is needed.
        let (sender, receiver) = mpsc::channel(0);
        Self {
            sender: Arc::new(sender),
            receiver,
        }
    }

    pub(crate) fn handle(&self) -> RuntimeHandle {
        RuntimeHandle {
            sender: Arc::downgrade(&self.sender),
        }
    }

    pub(crate) async fn run<F: Future>(self, main: F) -> F::Output {
        let Self {
            sender,
            mut receiver,
        } = self;
        drop(operations::spawn_task(async move {
            while let Some(start) = receiver.next().await {
                start();
            }
        }));
        // Handles may open clients until main finishes. Existing clients
        // keep the dispatcher alive under ExitBehavior::WhenEmpty.
        let _keep_open = sender;
        main.await
    }
}

/// Opens channels to a runtime before or during its next `block_on` call.
/// A handle alone does not keep the runtime running.
#[derive(Clone)]
pub struct RuntimeHandle {
    sender: Weak<mpsc::Sender<Job>>,
}

impl RuntimeHandle {
    /// Open a client that invokes `f` on the destination runtime. The future
    /// returned by `f` need not be `Send`. Use separate clients for parallel calls.
    pub async fn open_channel<F, T, R>(&self, f: F) -> Result<RuntimeClientPipe<T, R>, Errno>
    where
        F: AsyncFnMut(T) -> R + 'static + Send + Clone,
        T: Send + 'static,
        R: Send + 'static,
    {
        Ok(RuntimeClientPipe {
            client: Some(self.client(f)?),
        })
    }

    /// Open a client for blocking calls from outside an async runtime.
    pub fn open_channel_sync<F, T, R>(&self, f: F) -> Result<RuntimeClientPipeSync<T, R>, Errno>
    where
        F: AsyncFnMut(T) -> R + 'static + Send + Clone,
        T: Send + 'static,
        R: Send + 'static,
    {
        Ok(RuntimeClientPipeSync {
            client: Mutex::new(self.client(f)?),
        })
    }

    fn client<F, T, R>(&self, f: F) -> Result<Client<T, R>, Errno>
    where
        F: AsyncFnMut(T) -> R + 'static + Send + Clone,
        T: Send + 'static,
        R: Send + 'static,
    {
        let sender = self.sender.upgrade().ok_or(Errno::PIPE)?;
        Ok(Client {
            sender: (*sender).clone(),
            job: Box::new(move |value, reply| invocation(f.clone(), value, reply)),
        })
    }
}

fn invocation<T, R>(
    mut call: impl AsyncFnMut(T) -> R + Send + 'static,
    value: T,
    reply: Reply<R>,
) -> Job
where
    T: Send + 'static,
    R: Send + 'static,
{
    Box::new(move || {
        drop(operations::spawn_task(async move {
            let result = AssertUnwindSafe(async move { call(value).await })
                .catch_unwind()
                .await;
            let _ = reply.send(result);
        }));
    })
}

struct Client<T, R> {
    sender: mpsc::Sender<Job>,
    job: Box<dyn Fn(T, Reply<R>) -> Job + Send>,
}

impl<T, R> Client<T, R> {
    async fn invoke(&mut self, value: T) -> Result<std::thread::Result<R>, Errno> {
        // A canceled caller drops only its own reply. Its result cannot
        // satisfy a later invocation on the same client.
        let (reply, result) = oneshot::channel();
        self.sender
            .feed((self.job)(value, reply))
            .await
            .map_err(|_| Errno::PIPE)?;
        result.await.map_err(|_| Errno::PIPE)
    }
}

/// An asynchronous client for a function on another runtime.
pub struct RuntimeClientPipe<T, R> {
    client: Option<Client<T, R>>,
}

impl<T, R> RuntimeClientPipe<T, R> {
    /// Run the function on the destination runtime and propagate its panic.
    /// Dropping this future does not stop work already submitted.
    pub async fn invoke(&mut self, value: T) -> Result<R, Errno> {
        let call = self.client.as_mut().ok_or(Errno::PIPE)?.invoke(value);
        let result = if let Some(canceled) = TaskState::register_scoped_call() {
            match select(canceled, std::pin::pin!(call)).await {
                Either::Left(_) => return Err(Errno::CANCELED),
                Either::Right((result, _)) => result,
            }
        } else {
            call.await
        };
        match result? {
            Ok(result) => Ok(result),
            Err(panic) => resume_unwind(panic),
        }
    }

    /// Release this client without waiting for the destination runtime.
    pub async fn close(&mut self) -> Result<(), Errno> {
        self.client.take().ok_or(Errno::PIPE)?;
        Ok(())
    }
}

/// A blocking client. Calls from multiple threads are serialized.
pub struct RuntimeClientPipeSync<T, R> {
    client: Mutex<Client<T, R>>,
}

impl<T, R> RuntimeClientPipeSync<T, R> {
    /// Block until the function returns or panics. Do not call from an async task.
    pub fn invoke(&self, value: T) -> Result<R, Errno> {
        let result = futures::executor::block_on(self.client.lock().unwrap().invoke(value))?;
        match result {
            Ok(result) => Ok(result),
            Err(panic) => resume_unwind(panic),
        }
    }
}

#[cfg(test)]
mod test {
    use std::{panic::AssertUnwindSafe, rc::Rc};

    use futures::{FutureExt, channel::oneshot};

    use crate::{Errno, Runtime, configuration::Configuration, operations};

    #[test]
    fn invoke_runs_local_futures_and_propagates_panics() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        let owner = std::thread::current().id();
        let result = runtime.block_on(async move {
            let mut client = handle
                .open_channel(async move |fail: bool| {
                    let local = Rc::new(std::thread::current().id());
                    operations::yield_io().await;
                    assert!(!fail, "remote panic");
                    *local
                })
                .await
                .unwrap();
            let panic = AssertUnwindSafe(client.invoke(true))
                .catch_unwind()
                .await
                .unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"remote panic"));
            assert_eq!(client.invoke(false).await.unwrap(), owner);
            client.close().await.unwrap();
            assert_eq!(client.invoke(false).await, Err(Errno::PIPE));
        });
        assert!(matches!(result, Some(Ok(()))));
    }

    #[test]
    fn invoke_test() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        let owner = std::thread::current().id();
        let (done, finished) = oneshot::channel();
        let worker = std::thread::spawn(move || {
            let mut other = Runtime::new(1, Configuration::new());
            other
                .block_on(async move {
                    let mut client = handle
                        .open_channel(async |n: i32| (std::thread::current().id(), n * 2))
                        .await
                        .unwrap();
                    assert_eq!(client.invoke(42).await.unwrap(), (owner, 84));
                    done.send(()).unwrap();
                })
                .unwrap()
                .unwrap();
        });
        runtime.block_on(finished).unwrap().unwrap().unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn invoke_sync_test() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        let client = handle.open_channel_sync(async |n: i32| n * 2).unwrap();
        let worker = std::thread::spawn(move || client.invoke(42));
        runtime.block_on(async {}).unwrap().unwrap();
        assert_eq!(worker.join().unwrap(), Ok(84));
        assert!(matches!(
            handle.open_channel_sync(async |()| ()),
            Err(Errno::PIPE)
        ));
    }

    #[test]
    fn shutdown_releases_a_blocked_caller() {
        use crate::configuration::ExitBehavior;

        let mut runtime = Runtime::new(
            0,
            Configuration::new().set_exit_behavior(ExitBehavior::WhenMainTaskCompletes),
        );
        let handle = runtime.get_handle();
        let (started, ready) = oneshot::channel();
        let client = handle
            .open_channel_sync(async |started: oneshot::Sender<()>| {
                started.send(()).unwrap();
                std::future::pending::<()>().await
            })
            .unwrap();
        let worker = std::thread::spawn(move || client.invoke(started));
        runtime.block_on(ready).unwrap().unwrap().unwrap();
        assert_eq!(worker.join().unwrap(), Err(Errno::PIPE));
    }

    #[test]
    fn canceling_a_scope_stops_waiting_for_its_reply() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        runtime
            .block_on(async move {
                let mut client = handle.open_channel(async |n: i32| n).await.unwrap();
                operations::io_scope(async || {
                    let mut call = std::pin::pin!(client.invoke(1));
                    assert!(futures::poll!(call.as_mut()).is_pending());
                    operations::io_scope_cancel();
                    assert_eq!(call.now_or_never(), Some(Err(Errno::CANCELED)));
                })
                .await;
                assert_eq!(client.invoke(2).await, Ok(2));
            })
            .unwrap()
            .unwrap();
    }

    #[test]
    fn scope_exit_cancels_a_call_polled_inside_it() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        runtime
            .block_on(async move {
                let mut client = handle.open_channel(async |n: i32| n).await.unwrap();
                let mut call = std::pin::pin!(client.invoke(1));
                operations::io_scope(async || {
                    assert!(futures::poll!(call.as_mut()).is_pending());
                })
                .await;
                assert_eq!(call.now_or_never(), Some(Err(Errno::CANCELED)));
            })
            .unwrap()
            .unwrap();
    }

    #[test]
    fn abandoned_reply_does_not_reach_the_next_call() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        runtime
            .block_on(async move {
                let mut client = handle.open_channel(async |n: i32| n).await.unwrap();
                assert!(client.invoke(1).now_or_never().is_none());
                assert_eq!(client.invoke(2).await, Ok(2));
            })
            .unwrap()
            .unwrap();
    }
}
