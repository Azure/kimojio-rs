// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::{cell::Cell, collections::VecDeque, rc::Rc, time::Instant};

use crate::{
    ChannelError, MutInPlaceCell,
    async_event::{WaitFuture, WaitList, WaitSource},
};

/// Creates a new unbounded channel. The channel can be used to send messages
/// between tasks. Sending never blocks. The channel closes when its receiver
/// or all senders are dropped. A sender can also close the channel explicitly.
/// The receiver can still receive queued messages after the channel closes.
pub fn async_channel_unbounded<T>() -> (SenderUnbounded<T>, ReceiverUnbounded<T>) {
    let inner = Rc::new(AsyncChannelUnbounded::new());
    (
        SenderUnbounded {
            inner: inner.clone(),
        },
        ReceiverUnbounded { inner },
    )
}

/// Creates a new unbounded channel with a specified capacity. The channel can
/// be used to send messages between tasks. Sending never blocks. The channel is
/// closed when its receiver or all senders are dropped. A sender can also close
/// the channel explicitly. The receiver can still receive queued messages after
/// the channel closes.
pub fn async_channel_unbounded_with_capacity<T>(
    capacity: usize,
) -> (SenderUnbounded<T>, ReceiverUnbounded<T>) {
    let inner = Rc::new(AsyncChannelUnbounded::with_capacity(capacity));
    (
        SenderUnbounded {
            inner: inner.clone(),
        },
        ReceiverUnbounded { inner },
    )
}

/// A sender that can be used to send messages to an unbounded channel.
/// When all senders are dropped, the channel closes. The receiver can still
/// receive queued messages.
pub struct SenderUnbounded<T> {
    inner: Rc<AsyncChannelUnbounded<T>>,
}

impl<T> SenderUnbounded<T> {
    /// Sends a message to the channel. Sending never blocks, but if the channel
    /// is closed, the message will be returned.
    pub fn send(&self, message: T) -> Result<(), T> {
        self.inner.send(message)
    }

    /// Closes the channel. Any further attempts to send messages will return an
    /// error. Messages already in the channel can still be received.
    pub fn close(&self) {
        self.inner.close()
    }

    /// Returns `true` if the channel is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns the number of messages in the channel.
    pub fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<T> Clone for SenderUnbounded<T> {
    fn clone(&self) -> Self {
        let inner = self.inner.clone();
        inner.increment_sender_count();
        Self { inner }
    }
}

impl<T> Drop for SenderUnbounded<T> {
    fn drop(&mut self) {
        self.inner.decrement_sender_count()
    }
}

/// A receiver that can be used to receive messages from an unbounded channel.
/// Dropping the receiver closes the channel and prevents further sends.
pub struct ReceiverUnbounded<T> {
    inner: Rc<AsyncChannelUnbounded<T>>,
}

impl<T> ReceiverUnbounded<T> {
    /// Attempts to receive a message from the channel without blocking.
    /// If the channel is closed, returns `ChannelClosedError`.
    pub fn try_recv(&self) -> Result<Option<T>, ChannelError> {
        self.inner.try_recv()
    }

    /// Receives a message from the channel, blocking until a message is available
    /// or the channel is closed.
    pub async fn recv(&self) -> Result<T, ChannelError> {
        self.inner.recv(None).await
    }

    /// Receives a message from the channel, blocking until a message is available,
    /// the channel is closed, or the deadline is reached.
    pub async fn recv_with_deadline(&self, deadline: Option<Instant>) -> Result<T, ChannelError> {
        self.inner.recv(deadline).await
    }
}

// ReceiverUnbounded must not be Clone unless the Drop implementation is updated
// to support that.
static_assertions::const_assert!(impls::impls!(ReceiverUnbounded<()>: !Clone));

impl<T> Drop for ReceiverUnbounded<T> {
    fn drop(&mut self) {
        self.inner.close();
    }
}

struct ChannelQueue<T> {
    items: VecDeque<T>,
    closed: bool,
}

struct AsyncChannelUnbounded<T> {
    queue: MutInPlaceCell<ChannelQueue<T>>,
    receivers: WaitList,
    sender_count: Cell<usize>,
}

// Ensure that AsyncChannelUnbounded is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncChannelUnbounded<()>: !Send & !Sync));

impl<T> AsyncChannelUnbounded<T> {
    fn new() -> Self {
        Self::with_capacity(0)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self {
            queue: MutInPlaceCell::new(ChannelQueue {
                items: VecDeque::with_capacity(capacity),
                closed: false,
            }),
            receivers: WaitList::new(),
            sender_count: Cell::new(1),
        }
    }

    fn send(&self, message: T) -> std::result::Result<(), T> {
        self.queue.use_mut(|queue| {
            if queue.closed {
                return Err(message);
            }
            queue.items.push_back(message);
            Ok(())
        })?;
        self.receivers.wake_all();
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.queue.use_mut(|queue| queue.items.is_empty())
    }

    fn len(&self) -> usize {
        self.queue.use_mut(|queue| queue.items.len())
    }

    fn try_recv(&self) -> std::result::Result<Option<T>, ChannelError> {
        self.queue.use_mut(|queue| match queue.items.pop_front() {
            Some(item) => Ok(Some(item)),
            None if queue.closed => Err(ChannelError::Closed),
            None => Ok(None),
        })
    }

    async fn recv(&self, deadline: Option<Instant>) -> std::result::Result<T, ChannelError> {
        self.receivers
            .wait_until_with_deadline(
                || {
                    self.queue
                        .use_mut(|queue| queue.closed || !queue.items.is_empty())
                },
                deadline,
            )
            .await?;
        self.queue
            .use_mut(|queue| queue.items.pop_front().ok_or(ChannelError::Closed))
    }

    fn close(&self) {
        self.queue.use_mut(|queue| queue.closed = true);
        self.receivers.wake_all();
    }

    fn increment_sender_count(&self) {
        let sender_count = self.sender_count.get() + 1;
        self.sender_count.set(sender_count);
    }

    fn decrement_sender_count(&self) {
        let sender_count = self.sender_count.get() - 1;
        self.sender_count.set(sender_count);

        if sender_count == 0 {
            self.close();
        }
    }
}

impl<T> Default for AsyncChannelUnbounded<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Creates a new channel. The channel can be used to send messages between
/// tasks. Sending blocks until the message is received. The channel is closed
/// when the sender is dropped or can be closed explicitly by the sender.
///
/// There is no buffering so attempting to send a message when a previous
/// message has not been received blocks.
pub fn async_channel<T>() -> (Sender<T>, Receiver<T>) {
    let inner = Rc::new(AsyncChannel::new());
    (
        Sender {
            inner: inner.clone(),
        },
        Receiver { inner },
    )
}

/// A sender that can be used to send messages to a channel. If the sender is
/// dropped, the channel will be closed.
pub struct Sender<T> {
    inner: Rc<AsyncChannel<T>>,
}

impl<T> Sender<T> {
    /// Sends a message to the channel. Sending blocks until the previous
    /// message has been received. In other words, only one message can be
    /// in flight in the channel at a time.  If the channel is closed, the
    /// message will be returned.
    pub async fn send(&self, message: T) -> Result<(), T> {
        self.inner.send(message).await
    }

    pub fn try_send(&self, message: T) -> Result<(), SendError<T>> {
        self.inner.try_send(message)
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        let inner = self.inner.clone();
        inner.increment_sender_count();
        Self { inner }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.inner.decrement_sender_count();
    }
}

/// A receiver that can be used to receive messages from a channel.
pub struct Receiver<T> {
    inner: Rc<AsyncChannel<T>>,
}

impl<T> Receiver<T> {
    /// Attempts to receive a message from the channel without blocking.
    pub fn try_recv(&self) -> Result<Option<T>, ChannelError> {
        self.inner.try_recv()
    }

    /// Receives a message from the channel, blocking until a message is available
    /// or the channel is closed.
    pub async fn recv(&self) -> Result<T, ChannelError> {
        self.inner.recv().await
    }
}
// Receiver should not be Clone unless the Drop implementation is updated
// to support that.
static_assertions::const_assert!(impls::impls!(Receiver<()>: !Clone));

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.inner.close();
    }
}

struct AsyncChannelValue<T> {
    value: Option<T>,
    closed: bool,
}

struct AsyncChannel<T> {
    item: MutInPlaceCell<AsyncChannelValue<T>>,
    waiters: WaitList,
    sender_count: Cell<usize>,
}

// Ensure that AsyncChannel is always !Send and !Sync
static_assertions::const_assert!(impls::impls!(AsyncChannel<()>: !Send & !Sync));

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum SendError<T> {
    ChannelClosed(T),
    ChannelFull(T),
}

struct ChannelSendSource<'a, T> {
    channel: &'a AsyncChannel<T>,
}

impl<T> WaitSource for ChannelSendSource<'_, T> {
    fn is_complete(&self) -> bool {
        self.channel
            .item
            .use_mut(|item| item.closed || item.value.is_none())
    }

    fn waiters(&self) -> &WaitList {
        &self.channel.waiters
    }
}

struct ChannelRecvSource<'a, T> {
    channel: &'a AsyncChannel<T>,
}

impl<T> WaitSource for ChannelRecvSource<'_, T> {
    fn is_complete(&self) -> bool {
        self.channel
            .item
            .use_mut(|item| item.closed || item.value.is_some())
    }

    fn waiters(&self) -> &WaitList {
        &self.channel.waiters
    }
}

impl<T> AsyncChannel<T> {
    fn new() -> Self {
        Self {
            item: MutInPlaceCell::new(AsyncChannelValue {
                value: None,
                closed: false,
            }),
            waiters: WaitList::new(),
            sender_count: Cell::new(1),
        }
    }

    async fn send(&self, mut message: T) -> Result<(), T> {
        loop {
            match self.try_send(message) {
                Ok(()) => return Ok(()),
                Err(SendError::ChannelFull(m)) => {
                    message = m;
                    if let Err(_canceled_error) =
                        WaitFuture::new(ChannelSendSource { channel: self }).await
                    {
                        return Err(message);
                    }
                }
                Err(SendError::ChannelClosed(m)) => return Err(m),
            }
        }
    }

    fn try_send(&self, message: T) -> Result<(), SendError<T>> {
        self.item.use_mut(|item| {
            if !item.closed {
                if item.value.is_none() {
                    item.value = Some(message);
                    Ok(())
                } else {
                    Err(SendError::ChannelFull(message))
                }
            } else {
                Err(SendError::ChannelClosed(message))
            }
        })?;
        self.waiters.wake_all();
        Ok(())
    }

    fn try_recv(&self) -> Result<Option<T>, ChannelError> {
        let value = self.item.use_mut(|item| {
            if let Some(value) = item.value.take() {
                Ok(Some(value))
            } else if !item.closed {
                Ok(None)
            } else {
                Err(ChannelError::Closed)
            }
        })?;
        if value.is_some() {
            self.waiters.wake_all();
        }
        Ok(value)
    }

    async fn recv(&self) -> Result<T, ChannelError> {
        loop {
            if let Some(value) = self.try_recv()? {
                return Ok(value);
            }

            WaitFuture::new(ChannelRecvSource { channel: self }).await?;
        }
    }

    fn close(&self) {
        self.item.use_mut(|item| item.closed = true);
        self.waiters.wake_all();
    }

    fn increment_sender_count(&self) {
        let sender_count = self.sender_count.get() + 1;
        self.sender_count.set(sender_count);
    }

    fn decrement_sender_count(&self) {
        let sender_count = self.sender_count.get() - 1;
        self.sender_count.set(sender_count);

        if sender_count == 0 {
            self.close();
        }
    }
}

impl<T> Default for AsyncChannel<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod test {
    use std::{
        future::Future,
        pin::pin,
        rc::Rc,
        sync::{Arc, atomic::Ordering},
        task::Poll,
    };

    use super::{
        AsyncChannel, ChannelError, SendError, async_channel, async_channel_unbounded,
        async_channel_unbounded_with_capacity,
    };
    use crate::operations;

    use crate::test_support::{WakeCount, assert_ready, expect_progress, poll_counted};

    #[derive(Default)]
    struct AsyncBiChannel<T> {
        channel1: Rc<AsyncChannel<T>>,
        channel2: Rc<AsyncChannel<T>>,
    }

    impl<T> AsyncBiChannel<T> {
        pub fn new() -> (Self, Self) {
            let channel1 = Rc::new(AsyncChannel::default());
            let channel2 = Rc::new(AsyncChannel::default());
            (
                Self {
                    channel1: channel1.clone(),
                    channel2: channel2.clone(),
                },
                Self {
                    channel1: channel2,
                    channel2: channel1,
                },
            )
        }

        pub fn send(&self, message: T) -> impl Future<Output = Result<(), T>> + '_ {
            self.channel1.send(message)
        }
        pub fn recv(&self) -> impl Future<Output = Result<T, ChannelError>> + '_ {
            self.channel2.recv()
        }
        pub fn try_recv(&self) -> Result<Option<T>, ChannelError> {
            self.channel2.try_recv()
        }
    }

    #[crate::test]
    async fn channel_test() {
        let (client, server) = AsyncBiChannel::new();
        let t1 = {
            operations::spawn_task(async move {
                loop {
                    let message = expect_progress(server.recv()).await.unwrap();
                    if message > 0 {
                        expect_progress(server.send(message + 1))
                            .await
                            .expect("channel closed");
                    } else {
                        break;
                    }
                }
            })
        };

        for message in 1..10 {
            expect_progress(client.send(message))
                .await
                .expect("channel closed");
            let response = expect_progress(client.recv()).await.unwrap();
            assert_eq!(response, message + 1);
        }

        expect_progress(client.send(-1))
            .await
            .expect("channel closed");
        expect_progress(t1).await.unwrap();
    }

    #[crate::test]
    async fn channel_test_try() {
        let (client, server) = AsyncBiChannel::new();
        let t1 = {
            operations::spawn_task(async move {
                loop {
                    let message = if let Some(message) = server.try_recv().expect("channel closed")
                    {
                        message
                    } else {
                        expect_progress(server.recv()).await.unwrap()
                    };
                    if message > 0 {
                        expect_progress(server.send(message + 1))
                            .await
                            .expect("channel closed");
                    } else {
                        break;
                    }
                }
            })
        };

        for message in 1..10 {
            for _ in 0..2 {
                expect_progress(client.send(message))
                    .await
                    .expect("channel closed");
            }
            for _ in 0..2 {
                let response = if let Some(response) = client.try_recv().expect("channel closed") {
                    response
                } else {
                    expect_progress(client.recv()).await.unwrap()
                };
                assert_eq!(response, message + 1);
            }
        }

        expect_progress(client.send(-1))
            .await
            .expect("channel closed");
        expect_progress(t1).await.unwrap();
    }

    #[crate::test]
    async fn unbounded_channel_test() {
        let (channel1_tx, channel1_rx) = async_channel_unbounded();
        let (channel2_tx, channel2_rx) = async_channel_unbounded();
        let t1 = {
            operations::spawn_task(async move {
                loop {
                    let message = expect_progress(channel1_rx.recv()).await.unwrap();
                    if message > 0 {
                        channel2_tx.send(message + 1).unwrap();
                    } else {
                        break;
                    }
                }
            })
        };

        for message in 1..10 {
            channel1_tx.send(message).unwrap();
            let response = expect_progress(channel2_rx.recv()).await.unwrap();
            assert_eq!(response, message + 1);
        }

        for message in 1..10 {
            channel1_tx.send(message).unwrap();
            channel1_tx.send(10 * message).unwrap();
            let response = expect_progress(channel2_rx.recv()).await.unwrap();
            assert_eq!(response, message + 1);
            let response = expect_progress(channel2_rx.recv()).await.unwrap();
            assert_eq!(response, 10 * message + 1);
        }

        channel1_tx.send(-1).unwrap();
        expect_progress(t1).await.unwrap();
    }

    #[crate::test]
    async fn test_recv_when_sender_dropped() {
        let (channel1_tx, channel1_rx) = async_channel_unbounded();
        channel1_tx.send(1).unwrap();
        channel1_tx.send(2).unwrap();
        drop(channel1_tx);

        assert_eq!(1, assert_ready(channel1_rx.recv()).unwrap());
        assert_eq!(2, assert_ready(channel1_rx.recv()).unwrap());
        assert_eq!(Err(ChannelError::Closed), assert_ready(channel1_rx.recv()));
    }
    #[crate::test]
    async fn test_send_when_receiver_dropped() {
        let (channel1_tx, channel1_rx) = async_channel();
        drop(channel1_rx);
        assert_eq!(Err(SendError::ChannelClosed(3)), channel1_tx.try_send(3));
    }

    #[crate::test]
    async fn test_blocked_send_when_receiver_dropped() {
        let (tx, rx) = async_channel();
        let tx_clone = tx.clone();
        tx.try_send(1).unwrap();

        let send_wakes = Arc::new(WakeCount::default());
        let cloned_send_wakes = Arc::new(WakeCount::default());
        let mut send = pin!(tx.send(2));
        let mut cloned_send = pin!(tx_clone.send(3));
        assert_eq!(Poll::Pending, poll_counted(send.as_mut(), &send_wakes));
        assert_eq!(
            Poll::Pending,
            poll_counted(cloned_send.as_mut(), &cloned_send_wakes)
        );

        drop(rx);

        assert_eq!(send_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(cloned_send_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(Err(SendError::ChannelClosed(4)), tx.try_send(4));
        assert_eq!(
            Poll::Ready(Err(2)),
            poll_counted(send.as_mut(), &send_wakes)
        );
        assert_eq!(
            Poll::Ready(Err(3)),
            poll_counted(cloned_send.as_mut(), &cloned_send_wakes)
        );
    }

    #[crate::test]
    async fn test_blocked_send_resumes_after_receive() {
        let (tx, rx) = async_channel();
        tx.try_send(1).unwrap();

        let wakes = Arc::new(WakeCount::default());
        let mut send = pin!(tx.send(2));
        assert_eq!(Poll::Pending, poll_counted(send.as_mut(), &wakes));
        assert_eq!(Ok(Some(1)), rx.try_recv());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        tx.try_send(3).unwrap();
        assert_eq!(Poll::Pending, poll_counted(send.as_mut(), &wakes));

        assert_eq!(Ok(Some(3)), rx.try_recv());
        assert_eq!(wakes.0.load(Ordering::SeqCst), 2);
        assert_eq!(Poll::Ready(Ok(())), poll_counted(send.as_mut(), &wakes));
        assert_eq!(Ok(Some(2)), rx.try_recv());
        assert_eq!(Ok(None), rx.try_recv());
    }

    #[crate::test]
    async fn test_blocked_recv_when_last_sender_dropped() {
        let (tx, rx) = async_channel::<i32>();
        let tx_clone = tx.clone();
        let recv_wakes = Arc::new(WakeCount::default());
        let mut recv = pin!(rx.recv());
        assert_eq!(Poll::Pending, poll_counted(recv.as_mut(), &recv_wakes));

        drop(tx);
        assert_eq!(recv_wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(Poll::Pending, poll_counted(recv.as_mut(), &recv_wakes));
        drop(tx_clone);

        assert_eq!(recv_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            Poll::Ready(Err(ChannelError::Closed)),
            poll_counted(recv.as_mut(), &recv_wakes)
        );
    }

    #[crate::test]
    async fn test_blocked_recv_resumes_after_send() {
        let (tx, rx) = async_channel();
        let recv_wakes = Arc::new(WakeCount::default());
        let mut recv = pin!(rx.recv());
        assert_eq!(Poll::Pending, poll_counted(recv.as_mut(), &recv_wakes));

        tx.try_send(1).unwrap();

        assert_eq!(recv_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(Poll::Ready(Ok(1)), poll_counted(recv.as_mut(), &recv_wakes));
        assert_eq!(Ok(None), rx.try_recv());
    }

    #[crate::test]
    async fn test_dropped_blocked_send_unregisters_waiter() {
        let (tx, rx) = async_channel();
        tx.try_send(1).unwrap();

        let canceled_wakes = Arc::new(WakeCount::default());
        let send_wakes = Arc::new(WakeCount::default());
        let mut canceled = Box::pin(tx.send(2));
        let mut send = pin!(tx.send(3));
        assert_eq!(
            Poll::Pending,
            poll_counted(canceled.as_mut(), &canceled_wakes)
        );
        assert_eq!(Poll::Pending, poll_counted(send.as_mut(), &send_wakes));
        drop(canceled);

        assert_eq!(Ok(Some(1)), rx.try_recv());

        assert_eq!(canceled_wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(send_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            Poll::Ready(Ok(())),
            poll_counted(send.as_mut(), &send_wakes)
        );
        assert_eq!(Ok(Some(3)), rx.try_recv());
        assert_eq!(Ok(None), rx.try_recv());
    }

    #[crate::test]
    async fn test_dropped_blocked_recv_unregisters_waiter() {
        let (tx, rx) = async_channel();
        let canceled_wakes = Arc::new(WakeCount::default());
        let recv_wakes = Arc::new(WakeCount::default());
        let mut canceled = Box::pin(rx.recv());
        let mut recv = pin!(rx.recv());
        assert_eq!(
            Poll::Pending,
            poll_counted(canceled.as_mut(), &canceled_wakes)
        );
        assert_eq!(Poll::Pending, poll_counted(recv.as_mut(), &recv_wakes));
        drop(canceled);

        tx.try_send(1).unwrap();

        assert_eq!(canceled_wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(recv_wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(Poll::Ready(Ok(1)), poll_counted(recv.as_mut(), &recv_wakes));
        assert_eq!(Ok(None), rx.try_recv());
    }

    #[crate::test]
    async fn test_canceled_ready_send_does_not_complete_waiting_recv() {
        let (tx, rx) = async_channel();
        tx.try_send(1).unwrap();
        let mut send = Box::pin(tx.send(2));
        assert_eq!(Poll::Pending, futures::poll!(send.as_mut()));
        assert_eq!(Ok(Some(1)), rx.try_recv());

        let recv_wakes = Arc::new(WakeCount::default());
        let mut recv = pin!(rx.recv());
        assert_eq!(Poll::Pending, poll_counted(recv.as_mut(), &recv_wakes));
        drop(send);
        assert_eq!(Poll::Pending, poll_counted(recv.as_mut(), &recv_wakes));

        let wakes = recv_wakes.0.load(Ordering::SeqCst);
        tx.try_send(3).unwrap();
        assert_eq!(recv_wakes.0.load(Ordering::SeqCst), wakes + 1);
        assert_eq!(Poll::Ready(Ok(3)), poll_counted(recv.as_mut(), &recv_wakes));
        assert_eq!(Ok(None), rx.try_recv());
    }

    #[crate::test]
    async fn test_canceled_ready_recv_does_not_complete_waiting_send() {
        let (tx, rx) = async_channel();
        let mut recv = Box::pin(rx.recv());
        assert_eq!(Poll::Pending, futures::poll!(recv.as_mut()));
        tx.try_send(1).unwrap();

        let send_wakes = Arc::new(WakeCount::default());
        let mut send = pin!(tx.send(2));
        assert_eq!(Poll::Pending, poll_counted(send.as_mut(), &send_wakes));
        drop(recv);
        assert_eq!(Poll::Pending, poll_counted(send.as_mut(), &send_wakes));

        let wakes = send_wakes.0.load(Ordering::SeqCst);
        assert_eq!(Ok(Some(1)), rx.try_recv());
        assert_eq!(send_wakes.0.load(Ordering::SeqCst), wakes + 1);
        assert_eq!(
            Poll::Ready(Ok(())),
            poll_counted(send.as_mut(), &send_wakes)
        );
        assert_eq!(Ok(Some(2)), rx.try_recv());
        assert_eq!(Ok(None), rx.try_recv());
    }

    #[test]
    fn test_unbounded_send_when_receiver_dropped() {
        let (tx, rx) = async_channel_unbounded();
        let tx_clone = tx.clone();
        drop(rx);

        assert_eq!(Err(1), tx.send(1));
        assert_eq!(Err(2), tx_clone.send(2));
    }

    #[test]
    fn test_unbounded_send_when_receiver_dropped_with_capacity() {
        let (tx, rx) = async_channel_unbounded_with_capacity(5);
        let tx_clone = tx.clone();
        tx.send(1).unwrap();
        drop(rx);

        assert_eq!(Err(2), tx.send(2));
        assert_eq!(Err(3), tx_clone.send(3));
    }

    #[crate::test]
    async fn test_async_channel_recv_when_sender_dropped() {
        let (channel1_tx, channel1_rx) = async_channel();
        assert_ready(channel1_tx.send(1)).unwrap();
        drop(channel1_tx);

        assert_eq!(1, assert_ready(channel1_rx.recv()).unwrap());
        assert_eq!(Err(ChannelError::Closed), assert_ready(channel1_rx.recv()));

        let (channel1_tx, channel1_rx) = async_channel::<i32>();
        drop(channel1_tx);

        assert_eq!(Err(ChannelError::Closed), assert_ready(channel1_rx.recv()));
    }

    #[crate::test]
    async fn test_async_channel_unbounded_with_capacity() {
        let (tx, rx) = async_channel_unbounded_with_capacity(5);

        // Test that it works like a normal unbounded channel
        for i in 1..=10 {
            tx.send(i).unwrap();
        }

        for i in 1..=10 {
            let received = assert_ready(rx.recv()).unwrap();
            assert_eq!(received, i);
        }
    }

    #[crate::test]
    async fn test_sender_unbounded_close_and_status() {
        let (tx, rx) = async_channel_unbounded();

        // Test is_empty and len when empty
        assert!(tx.is_empty());
        assert_eq!(tx.len(), 0);

        // Send some messages
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        tx.send(3).unwrap();

        // Test is_empty and len with items
        assert!(!tx.is_empty());
        assert_eq!(tx.len(), 3);

        // Receive one message
        let msg = assert_ready(rx.recv()).unwrap();
        assert_eq!(msg, 1);
        assert_eq!(tx.len(), 2);

        // Test close functionality
        tx.close();

        // Should still be able to receive existing messages
        let msg = assert_ready(rx.recv()).unwrap();
        assert_eq!(msg, 2);
        let msg = assert_ready(rx.recv()).unwrap();
        assert_eq!(msg, 3);

        // Now should get channel closed error
        assert_eq!(Err(ChannelError::Closed), assert_ready(rx.recv()));

        // After close, sending should fail and return the message
        assert_eq!(Err(42), tx.send(42));
    }

    #[crate::test]
    async fn test_unbounded_send_after_close_returns_error() {
        let (tx, rx) = async_channel_unbounded();

        tx.send(1).unwrap();
        tx.close();

        // Send after close must fail
        assert_eq!(Err(2), tx.send(2));
        assert_eq!(Err(3), tx.send(3));

        // Previously queued message is still receivable
        assert_eq!(Ok(1), assert_ready(rx.recv()));

        // No more messages — channel is closed
        assert_eq!(Err(ChannelError::Closed), assert_ready(rx.recv()));
    }

    #[crate::test]
    async fn test_unbounded_cloned_sender_close_affects_all() {
        let (tx1, rx) = async_channel_unbounded();
        let tx2 = tx1.clone();

        tx1.send(1).unwrap();
        tx1.close();

        // Both senders should fail after close
        assert_eq!(Err(2), tx1.send(2));
        assert_eq!(Err(3), tx2.send(3));

        assert_eq!(Ok(1), assert_ready(rx.recv()));
        assert_eq!(Err(ChannelError::Closed), assert_ready(rx.recv()));
    }

    #[crate::test]
    async fn test_receiver_unbounded_try_recv() {
        let (tx, rx) = async_channel_unbounded();

        // Should return None when empty
        assert_eq!(Ok(None), rx.try_recv());

        // Send a message
        tx.send(42).unwrap();

        // Should receive the message
        assert_eq!(Ok(Some(42)), rx.try_recv());

        // Should return None again when empty
        assert_eq!(Ok(None), rx.try_recv());

        // Close the channel
        tx.close();

        // Should return ChannelError::Closed
        assert_eq!(Err(ChannelError::Closed), rx.try_recv());
    }

    #[crate::test]
    async fn unbounded_receive_rechecks_queue_after_another_receive_drains_it() {
        let (tx, rx) = async_channel_unbounded();
        let wakes = Arc::new(WakeCount::default());
        let mut recv = pin!(rx.recv());
        assert_eq!(poll_counted(recv.as_mut(), &wakes), Poll::Pending);
        tx.send(1).unwrap();
        assert_eq!(wakes.0.swap(0, Ordering::SeqCst), 1);
        assert_eq!(rx.try_recv(), Ok(Some(1)));
        assert_eq!(poll_counted(recv.as_mut(), &wakes), Poll::Pending);
        tx.close();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(assert_ready(recv), Err(ChannelError::Closed));
    }

    #[crate::test]
    async fn test_receiver_unbounded_recv_with_deadline() {
        let (tx, rx) = async_channel_unbounded();

        // Test timeout
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(10);
        let result = rx.recv_with_deadline(Some(deadline)).await;
        assert!(result.is_err());

        // Test successful receive with deadline
        tx.send(123).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        let result = rx.recv_with_deadline(Some(deadline)).await.unwrap();
        assert_eq!(result, 123);

        // Test no deadline (should behave like normal recv)
        let wakes = Arc::new(WakeCount::default());
        let mut recv = pin!(rx.recv_with_deadline(None));
        assert_eq!(poll_counted(recv.as_mut(), &wakes), Poll::Pending);
        tx.send(456).unwrap();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(assert_ready(recv), Ok(456));
    }

    #[crate::test]
    async fn test_sender_unbounded_clone() {
        let (tx, rx) = async_channel_unbounded();
        let tx_clone = tx.clone();

        // Both senders should work
        tx.send(1).unwrap();
        tx_clone.send(2).unwrap();

        // Receive both messages
        assert_eq!(1, assert_ready(rx.recv()).unwrap());
        assert_eq!(2, assert_ready(rx.recv()).unwrap());

        // Drop original sender
        drop(tx);

        // Clone should still work
        tx_clone.send(3).unwrap();
        assert_eq!(3, assert_ready(rx.recv()).unwrap());

        // Drop clone - now channel should close
        drop(tx_clone);
        assert_eq!(Err(ChannelError::Closed), assert_ready(rx.recv()));
    }

    #[crate::test]
    async fn test_sender_clone() {
        let (tx, rx) = async_channel();
        let tx_clone = tx.clone();

        // Test that both senders work
        let send_task1 = operations::spawn_task(async move {
            expect_progress(tx.send(1)).await.unwrap();
        });

        let send_task2 = operations::spawn_task(async move {
            expect_progress(tx_clone.send(2)).await.unwrap();
        });

        let recv_task = operations::spawn_task(async move {
            let msg1 = expect_progress(rx.recv()).await.unwrap();
            let msg2 = expect_progress(rx.recv()).await.unwrap();

            // Messages could arrive in any order
            let mut msgs = vec![msg1, msg2];
            msgs.sort();
            assert_eq!(msgs, vec![1, 2]);
        });

        expect_progress(send_task1).await.unwrap();
        expect_progress(send_task2).await.unwrap();
        expect_progress(recv_task).await.unwrap();
    }

    #[crate::test]
    async fn test_sender_clone_drop_behavior() {
        let (tx, rx) = async_channel();
        let tx_clone = tx.clone();

        // Send message with first sender and receive it
        assert_ready(tx.send(1)).unwrap();
        assert_eq!(1, assert_ready(rx.recv()).unwrap());

        // Drop original sender
        drop(tx);

        // Clone should still work
        assert_ready(tx_clone.send(2)).unwrap();
        assert_eq!(2, assert_ready(rx.recv()).unwrap());

        // Now drop clone - channel should close
        drop(tx_clone);

        // Channel should now be closed
        assert_eq!(Err(ChannelError::Closed), assert_ready(rx.recv()));
    }

    #[crate::test]
    async fn test_multiple_sender_unbounded_clones() {
        let (tx, rx) = async_channel_unbounded();

        // Create multiple clones
        let tx1 = tx.clone();
        let tx2 = tx.clone();
        let tx3 = tx.clone();

        // All should be able to send
        tx.send(1).unwrap();
        tx1.send(2).unwrap();
        tx2.send(3).unwrap();
        tx3.send(4).unwrap();

        // Receive all messages
        let mut received = Vec::new();
        for _ in 0..4 {
            received.push(assert_ready(rx.recv()).unwrap());
        }
        received.sort();
        assert_eq!(received, vec![1, 2, 3, 4]);

        // Drop all but one sender
        drop(tx);
        drop(tx1);
        drop(tx2);

        // Last sender should still work
        tx3.send(5).unwrap();
        assert_eq!(5, assert_ready(rx.recv()).unwrap());

        // Drop last sender
        drop(tx3);
        assert_eq!(Err(ChannelError::Closed), assert_ready(rx.recv()));
    }

    #[crate::test]
    async fn test_channel_try_send_error_variants() {
        let (tx, rx) = async_channel();

        // First send should succeed
        assert_eq!(Ok(()), tx.try_send(1));

        // Second send should fail with ChannelFull
        match tx.try_send(2) {
            Err(SendError::ChannelFull(2)) => {}
            other => panic!("Expected ChannelFull(2), got {other:?}"),
        }

        // Receive the first message
        assert_eq!(1, assert_ready(rx.recv()).unwrap());

        // Now second send should succeed
        assert_eq!(Ok(()), tx.try_send(2));

        // Drop receiver
        drop(rx);

        // Now send should fail with ChannelClosed
        match tx.try_send(3) {
            Err(SendError::ChannelClosed(3)) => {}
            other => panic!("Expected ChannelClosed(3), got {other:?}"),
        }
    }
}
