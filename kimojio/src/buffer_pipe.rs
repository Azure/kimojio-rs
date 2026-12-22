// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{
    AsyncStreamRead, AsyncStreamWrite, Errno, MutInPlaceCell, SplittableStream,
    async_event::WaitList,
};
use std::{cell::Cell, rc::Rc, time::Instant};

/// A simple in-memory pipe implementation for testing purposes.
///
/// Read and write directions close when their last owning handle is dropped.
/// Readers can drain buffered bytes after the final writer is dropped.
pub struct BufferPipe {
    read: BufferReadStream,
    write: BufferWriteStream,
}

impl BufferPipe {
    /// Creates a pair of connected buffer pipes for bidirectional communication.
    ///
    /// Each pipe can read from one buffer and write to the other.
    pub fn new() -> (Self, Self) {
        let a = Rc::new(BufferStream::new());
        let b = Rc::new(BufferStream::new());
        (
            Self {
                read: BufferReadStream::new(a.clone()),
                write: BufferWriteStream::new(b.clone()),
            },
            Self {
                read: BufferReadStream::new(b),
                write: BufferWriteStream::new(a),
            },
        )
    }
}

impl Clone for BufferPipe {
    fn clone(&self) -> Self {
        Self {
            read: BufferReadStream::new(self.read.0.clone()),
            write: BufferWriteStream::new(self.write.0.clone()),
        }
    }
}

impl Default for BufferPipe {
    fn default() -> Self {
        Self {
            read: BufferReadStream::new(Rc::default()),
            write: BufferWriteStream::new(Rc::default()),
        }
    }
}

impl AsyncStreamRead for BufferPipe {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        self.read.try_read(buffer, deadline).await
    }

    async fn read(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.read.read(buffer, deadline).await
    }
}

impl AsyncStreamWrite for BufferPipe {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.write.write(buffer, deadline).await
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        self.write.shutdown().await
    }

    async fn close(&mut self) -> Result<(), Errno> {
        self.read.0.close().await?;
        self.write.close().await
    }
}

impl SplittableStream for BufferPipe {
    type ReadStream = BufferReadStream;
    type WriteStream = BufferWriteStream;

    async fn split(self) -> Result<(Self::ReadStream, Self::WriteStream), Errno> {
        Ok((self.read, self.write))
    }
}

struct BufferStreamState {
    buffer: [u8; 1024],
    head: usize,
    amount: usize,
}

/// A single-direction in-memory buffer stream.
///
/// Provides async read and write operations backed by an in-memory buffer.
/// After closure, reads can drain buffered bytes. Once the buffer is empty,
/// `try_read` returns zero. An exact `read` returns an error if it cannot fill
/// the requested buffer.
pub struct BufferStream {
    state: MutInPlaceCell<BufferStreamState>,
    readers: WaitList,
    writers: WaitList,
    closed: Cell<bool>,
    reader_count: Cell<usize>,
    writer_count: Cell<usize>,
}

impl BufferStream {
    /// Creates a new empty buffer stream.
    pub fn new() -> Self {
        Self {
            state: MutInPlaceCell::new(BufferStreamState {
                buffer: [0; 1024],
                head: 0,
                amount: 0,
            }),
            readers: WaitList::new(),
            writers: WaitList::new(),
            closed: Cell::new(false),
            reader_count: Cell::new(0),
            writer_count: Cell::new(0),
        }
    }

    async fn try_read(&self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<usize, Errno> {
        self.readers
            .wait_until_with_deadline(
                || self.closed.get() || self.state.use_mut(|state| state.amount > 0),
                deadline,
            )
            .await?;
        let amount = self.state.use_mut(|state| {
            let amount = state
                .amount
                .min(state.buffer.len() - state.head)
                .min(buffer.len());
            buffer[..amount].copy_from_slice(&state.buffer[state.head..state.head + amount]);
            state.head = (state.head + amount) % state.buffer.len();
            state.amount -= amount;
            amount
        });
        if amount > 0 {
            self.writers.wake_all();
        }
        Ok(amount)
    }

    async fn read(&self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        let mut read_len = 0;
        while read_len < buffer.len() {
            let len = self.try_read(&mut buffer[read_len..], deadline).await?;
            if len == 0 {
                return Err(Errno::from_raw_os_error(crate::EPIPE));
            }
            read_len += len;
        }
        Ok(())
    }

    async fn write(&self, mut buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        if self.closed.get() {
            return Err(Errno::from_raw_os_error(crate::EPIPE));
        }

        while !buffer.is_empty() {
            self.writers
                .wait_until_with_deadline(
                    || {
                        self.closed.get()
                            || self
                                .state
                                .use_mut(|state| state.amount < state.buffer.len())
                    },
                    deadline,
                )
                .await?;
            if self.closed.get() {
                return Err(Errno::PIPE);
            }
            let amount = self.state.use_mut(|state| {
                let tail = (state.head + state.amount) % state.buffer.len();
                let free = state.buffer.len() - state.amount;
                let amount = free.min(state.buffer.len() - tail).min(buffer.len());
                debug_assert!(amount > 0, "writable pipe must make progress");
                state.buffer[tail..tail + amount].copy_from_slice(&buffer[..amount]);
                state.amount += amount;
                amount
            });
            buffer = &buffer[amount..];
            self.readers.wake_all();
        }

        Ok(())
    }

    async fn shutdown(&self) -> Result<(), Errno> {
        self.mark_closed();
        Ok(())
    }

    async fn close(&self) -> Result<(), Errno> {
        self.mark_closed();
        Ok(())
    }

    fn mark_closed(&self) {
        self.closed.set(true);
        self.readers.wake_all();
        self.writers.wake_all();
    }
}

impl Default for BufferStream {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncStreamRead for BufferStream {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        BufferStream::try_read(self, buffer, deadline).await
    }

    async fn read(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        BufferStream::read(self, buffer, deadline).await
    }
}

impl AsyncStreamWrite for BufferStream {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        BufferStream::write(self, buffer, deadline).await
    }

    async fn shutdown(&mut self) -> Result<(), Errno> {
        BufferStream::shutdown(self).await
    }

    async fn close(&mut self) -> Result<(), Errno> {
        BufferStream::close(self).await
    }
}

/// The read half of a `BufferPipe` after splitting.
///
/// When the last reader is dropped, further writes fail and blocked writers wake.
pub struct BufferReadStream(Rc<BufferStream>);

/// The write half of a `BufferPipe` after splitting.
///
/// When the last writer is dropped, the reader can drain buffered bytes and then observes EOF.
pub struct BufferWriteStream(Rc<BufferStream>);

// Cloning a half must also update its endpoint count.
static_assertions::const_assert!(impls::impls!(BufferReadStream: !Clone));
static_assertions::const_assert!(impls::impls!(BufferWriteStream: !Clone));

impl BufferReadStream {
    fn new(stream: Rc<BufferStream>) -> Self {
        stream.reader_count.set(stream.reader_count.get() + 1);
        Self(stream)
    }
}

impl Drop for BufferReadStream {
    fn drop(&mut self) {
        let readers = self.0.reader_count.get() - 1;
        self.0.reader_count.set(readers);
        if readers == 0 {
            self.0.mark_closed();
        }
    }
}

impl BufferWriteStream {
    fn new(stream: Rc<BufferStream>) -> Self {
        stream.writer_count.set(stream.writer_count.get() + 1);
        Self(stream)
    }
}

impl Drop for BufferWriteStream {
    fn drop(&mut self) {
        let writers = self.0.writer_count.get() - 1;
        self.0.writer_count.set(writers);
        if writers == 0 {
            self.0.mark_closed();
        }
    }
}

impl AsyncStreamRead for BufferReadStream {
    async fn try_read(
        &mut self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, Errno> {
        self.0.try_read(buffer, deadline).await
    }
    async fn read(&mut self, buffer: &mut [u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.0.read(buffer, deadline).await
    }
}

impl AsyncStreamWrite for BufferWriteStream {
    async fn write(&mut self, buffer: &[u8], deadline: Option<Instant>) -> Result<(), Errno> {
        self.0.write(buffer, deadline).await
    }
    async fn shutdown(&mut self) -> Result<(), Errno> {
        self.0.shutdown().await
    }
    async fn close(&mut self) -> Result<(), Errno> {
        self.0.close().await
    }
}

impl SplittableStream for BufferStream {
    type ReadStream = BufferReadStream;
    type WriteStream = BufferWriteStream;

    async fn split(self) -> Result<(Self::ReadStream, Self::WriteStream), Errno> {
        let write = Rc::new(self);
        let read = write.clone();

        Ok((BufferReadStream::new(read), BufferWriteStream::new(write)))
    }
}

#[cfg(test)]
mod test {
    use super::{BufferPipe, BufferStream};
    use crate::test_support::{WakeCount, assert_ready, expect_progress, poll_counted};
    use crate::{AsyncStreamRead, AsyncStreamWrite, Errno, SplittableStream};
    use std::{
        pin::pin,
        sync::{Arc, atomic::Ordering},
        task::Poll,
    };

    #[crate::test]
    async fn wrapped_write_stops_before_unread_bytes() {
        let (mut reader, mut writer) = BufferPipe::new();
        assert_ready(writer.write(&[1; 1024], None)).unwrap();
        assert_ready(reader.read(&mut [0; 3], None)).unwrap();
        let mut write = pin!(writer.write(b"abcd", None));
        let wakes = Arc::new(WakeCount::default());
        assert_eq!(poll_counted(write.as_mut(), &wakes), Poll::Pending);
        let mut rest = [0; 1021];
        assert_ready(reader.read(&mut rest, None)).unwrap();
        assert_eq!(rest, [1; 1021]);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert_ready(write).unwrap();
        let mut tail = [0; 4];
        assert_ready(reader.read(&mut tail, None)).unwrap();
        assert_eq!(&tail, b"abcd");
    }

    #[crate::test]
    async fn blocked_write_rechecks_space_and_honors_deadline() {
        let stream = BufferStream::new();
        let deadline = Some(crate::clock_now());
        assert_ready(stream.write(&[1; 1024], deadline)).unwrap();
        assert_eq!(
            assert_ready(stream.write(b"x", deadline)),
            Err(Errno::TIMEDOUT)
        );

        let wakes = Arc::new(WakeCount::default());
        let mut write = pin!(stream.write(b"x", None));
        assert_eq!(poll_counted(write.as_mut(), &wakes), Poll::Pending);
        assert_ready(stream.read(&mut [0], None)).unwrap();
        assert_eq!(wakes.0.swap(0, Ordering::SeqCst), 1);
        assert_ready(stream.write(b"y", deadline)).unwrap();
        assert_eq!(poll_counted(write.as_mut(), &wakes), Poll::Pending);
        stream.close().await.unwrap();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert_eq!(assert_ready(write), Err(Errno::PIPE));
    }

    #[crate::test]
    async fn try_read_honors_deadline_and_leaves_pipe_usable() {
        let (mut reader, mut writer) = BufferPipe::new();
        let mut byte = [0];
        let deadline = Some(crate::clock_now());
        assert_eq!(
            futures::poll!(pin!(reader.try_read(&mut byte, deadline))),
            Poll::Ready(Err(Errno::TIMEDOUT))
        );
        assert_ready(writer.write(b"x", None)).unwrap();
        assert_eq!(assert_ready(reader.try_read(&mut byte, deadline)), Ok(1));
        assert_eq!(byte, *b"x");
    }

    #[crate::test]
    async fn peer_close_last_pipe_drop_wakes_reader() {
        let (mut reader, peer) = BufferPipe::new();
        let last_peer = peer.clone();
        let mut buffer = [0; 1];
        let mut read = pin!(reader.try_read(&mut buffer, None));
        assert_eq!(Poll::Pending, futures::poll!(read.as_mut()));
        drop(peer);
        assert_eq!(Poll::Pending, futures::poll!(read.as_mut()));

        drop(last_peer);

        assert_eq!(Poll::Ready(Ok(0)), futures::poll!(read.as_mut()));
    }

    #[crate::test]
    async fn peer_close_last_pipe_drop_wakes_writer() {
        let (mut writer, peer) = BufferPipe::new();
        let last_peer = peer.clone();
        assert_ready(writer.write(&[1; 1024], None)).unwrap();
        let mut write = pin!(writer.write(b"x", None));
        assert_eq!(Poll::Pending, futures::poll!(write.as_mut()));
        drop(peer);
        assert_eq!(Poll::Pending, futures::poll!(write.as_mut()));

        drop(last_peer);

        assert_eq!(
            Poll::Ready(Err(Errno::PIPE)),
            futures::poll!(write.as_mut())
        );
    }

    #[crate::test]
    async fn peer_close_pipe_drop_rejects_fresh_write() {
        let (mut writer, peer) = BufferPipe::new();
        drop(peer);

        assert_eq!(Err(Errno::PIPE), assert_ready(writer.write(b"x", None)));
    }

    #[crate::test]
    async fn peer_close_pipe_drop_preserves_buffered_data() {
        let (mut reader, mut peer) = BufferPipe::new();
        assert_ready(peer.write(b"data", None)).unwrap();
        drop(peer);

        let mut buffer = [0; 4];
        assert_ready(reader.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"data");
        let mut read = pin!(reader.try_read(&mut buffer, None));
        assert_eq!(Poll::Ready(Ok(0)), futures::poll!(read.as_mut()));
    }

    #[crate::test]
    async fn peer_close_split_write_drop_wakes_reader() {
        let (mut reader, writer) = BufferStream::new().split().await.unwrap();
        let mut buffer = [0; 1];
        let mut read = pin!(reader.try_read(&mut buffer, None));
        assert_eq!(Poll::Pending, futures::poll!(read.as_mut()));

        drop(writer);

        assert_eq!(Poll::Ready(Ok(0)), futures::poll!(read.as_mut()));
    }

    #[crate::test]
    async fn peer_close_split_read_drop_wakes_writer() {
        let (reader, mut writer) = BufferStream::new().split().await.unwrap();
        assert_ready(writer.write(&[1; 1024], None)).unwrap();
        let mut write = pin!(writer.write(b"x", None));
        assert_eq!(Poll::Pending, futures::poll!(write.as_mut()));

        drop(reader);

        assert_eq!(
            Poll::Ready(Err(Errno::PIPE)),
            futures::poll!(write.as_mut())
        );
    }

    #[crate::test]
    async fn buffer_pipe_close_wakes_all_readers() {
        for shutdown in [false, true] {
            let (mut reader, mut writer) = BufferPipe::new();
            let mut other_reader = reader.clone();
            let mut first_buffer = [0; 1];
            let mut second_buffer = [0; 1];
            let mut first = pin!(reader.read(&mut first_buffer, None));
            let mut second = pin!(other_reader.read(&mut second_buffer, None));
            let first_wakes = Arc::new(WakeCount::default());
            let second_wakes = Arc::new(WakeCount::default());
            assert_eq!(Poll::Pending, poll_counted(first.as_mut(), &first_wakes));
            assert_eq!(Poll::Pending, poll_counted(second.as_mut(), &second_wakes));

            if shutdown {
                writer.shutdown().await.unwrap();
            } else {
                writer.close().await.unwrap();
            }

            assert_eq!(first_wakes.0.load(Ordering::SeqCst), 1);
            assert_eq!(second_wakes.0.load(Ordering::SeqCst), 1);
            assert_eq!(assert_ready(first), Err(Errno::PIPE));
            assert_eq!(assert_ready(second), Err(Errno::PIPE));
        }
    }

    #[crate::test]
    async fn buffer_stream_close_rejects_blocked_write() {
        for shutdown in [false, true] {
            let stream = BufferStream::new();
            assert_ready(stream.write(&[1; 1024], None)).unwrap();
            let mut write = pin!(stream.write(b"x", None));
            assert_eq!(Poll::Pending, futures::poll!(write.as_mut()));

            if shutdown {
                stream.shutdown().await.unwrap();
            } else {
                stream.close().await.unwrap();
            }

            assert_eq!(
                Poll::Ready(Err(Errno::from_raw_os_error(crate::EPIPE))),
                futures::poll!(write.as_mut())
            );
        }
    }

    #[crate::test]
    async fn buffer_stream_close_rejects_blocked_write_after_drain() {
        for shutdown in [false, true] {
            let stream = BufferStream::new();
            assert_ready(stream.write(&[1; 1024], None)).unwrap();
            let mut write = pin!(stream.write(b"x", None));
            assert_eq!(Poll::Pending, futures::poll!(write.as_mut()));

            if shutdown {
                stream.shutdown().await.unwrap();
            } else {
                stream.close().await.unwrap();
            }

            let mut buffer = [0; 1024];
            assert_ready(stream.read(&mut buffer, None)).unwrap();
            assert_eq!(buffer, [1; 1024]);
            assert_eq!(
                Poll::Ready(Err(Errno::from_raw_os_error(crate::EPIPE))),
                futures::poll!(write.as_mut())
            );
            assert_eq!(Ok(0), assert_ready(stream.try_read(&mut buffer, None)));
        }
    }

    #[crate::test]
    async fn buffer_stream_closed_try_read_eof_after_drain() {
        for shutdown in [false, true] {
            let stream = BufferStream::new();
            assert_ready(stream.write(b"x", None)).unwrap();
            if shutdown {
                stream.shutdown().await.unwrap();
            } else {
                stream.close().await.unwrap();
            }

            let mut buffer = [0; 1];
            assert_eq!(Ok(1), assert_ready(stream.try_read(&mut buffer, None)));
            assert_eq!(buffer, [b'x']);
            assert_eq!(Ok(0), assert_ready(stream.try_read(&mut buffer, None)));
            assert_eq!(Ok(0), assert_ready(stream.try_read(&mut buffer, None)));
        }
    }

    #[crate::test]
    async fn buffer_stream_closed_try_read_eof_is_stable() {
        for shutdown in [false, true] {
            let stream = BufferStream::new();
            if shutdown {
                stream.shutdown().await.unwrap();
            } else {
                stream.close().await.unwrap();
            }

            let mut buffer = [0; 1];
            assert_eq!(Ok(0), assert_ready(stream.try_read(&mut buffer, None)));
            assert_eq!(Ok(0), assert_ready(stream.try_read(&mut buffer, None)));
        }
    }

    #[crate::test]
    async fn buffer_stream_test_write_larger_than_internal_buffer() {
        let stream = BufferStream::new();
        let data = [[1; 1024], [2; 1024], [3; 1024], [4; 1024]];
        let mut write = pin!(stream.write(data.as_flattened(), None));
        let wakes = Arc::new(WakeCount::default());
        let mut buffer = [0; 1024];
        for chunk in &data[..3] {
            assert_eq!(poll_counted(write.as_mut(), &wakes), Poll::Pending);
            assert_ready(stream.read(&mut buffer, None)).unwrap();
            assert_eq!(&buffer, chunk);
            assert_eq!(wakes.0.swap(0, Ordering::SeqCst), 1);
        }
        assert_ready(write).unwrap();
        stream.shutdown().await.unwrap();
        assert_ready(stream.read(&mut buffer, None)).unwrap();
        assert_eq!(buffer, data[3]);
        assert_eq!(assert_ready(stream.read(&mut [0], None)), Err(Errno::PIPE));
    }

    #[crate::test]
    async fn buffer_stream_contiguous_full_buffer_test() {
        let stream = BufferStream::new();
        // Fill the stream completely.
        let data = [7u8; 1024];
        assert_ready(stream.write(&data, None)).unwrap();

        // Read back all data.
        let mut read_buf = [0u8; 1024];
        assert_ready(stream.read(&mut read_buf, None)).unwrap();
        assert_eq!(data, read_buf);
    }

    #[crate::test]
    async fn buffer_stream_interleaved_read_write_test() {
        let stream = BufferStream::new();
        // Write part of the data.
        assert_ready(stream.write(b"abc", None)).unwrap();
        // Perform a partial read.
        let mut buf = [0u8; 2];
        let amount = assert_ready(stream.try_read(&mut buf, None)).unwrap();
        assert_eq!(amount, 2);
        assert_eq!(&buf, b"ab");

        // Now write additional data.
        assert_ready(stream.write(b"defgh", None)).unwrap();

        // Read the remaining data.
        let mut buf2 = [0u8; 6];
        assert_ready(stream.read(&mut buf2, None)).unwrap();
        // Expected concatenation: "cdefgh"
        assert_eq!(&buf2, b"cdefgh");
    }

    #[crate::test]
    async fn buffer_stream_close_and_error_test() {
        let stream = BufferStream::new();
        assert_ready(stream.write(b"data", None)).unwrap();

        // Shut down the stream.
        stream.shutdown().await.unwrap();

        // Further writes must fail.
        let res2 = assert_ready(stream.write(b"more", None));
        assert!(res2.is_err());

        let mut buf = [0u8; 4];
        assert_ready(stream.read(&mut buf, None)).unwrap();
        assert_eq!(&buf, b"data");

        let res = assert_ready(stream.read(&mut buf, None));
        assert!(res.is_err());
        let res3 = assert_ready(stream.try_read(&mut buf, None));
        assert_eq!(Ok(0), res3);
    }

    #[crate::test]
    async fn buffer_stream_multiple_small_writes_test() {
        let stream = BufferStream::new();

        // Write several small chunks.
        let data: [&'static [u8]; 4] = [b"hello", b" ", b"world", b"!"];
        for chunk in data {
            assert_ready(stream.write(chunk, None)).unwrap();
        }

        // Read back the entire message.
        let mut result = vec![0u8; 12];
        assert_ready(stream.read(&mut result, None)).unwrap();
        assert_eq!(&result, b"hello world!");
    }

    #[crate::test]
    async fn buffer_stream_tests() {
        let mut buffer_stream = BufferStream::new();
        let mut buffer1 = [1; 1024];

        async fn expect(stream: &mut BufferStream, buffer: &[u8]) {
            let mut result_buffer = [0; 8192];
            let result_buffer = &mut result_buffer[0..buffer.len()];
            assert_ready(stream.read(result_buffer, None)).unwrap();
            assert_eq!(buffer, result_buffer);
        }

        async fn write_read(stream: &mut BufferStream, buffer: &[u8]) {
            assert_ready(stream.write(buffer, None)).unwrap();
            expect(stream, buffer).await;
        }

        write_read(&mut buffer_stream, &[1; 1024]).await;
        write_read(&mut buffer_stream, &[2; 512]).await;
        write_read(&mut buffer_stream, &[3; 512]).await;

        write_read(&mut buffer_stream, &[4; 512]).await;
        write_read(&mut buffer_stream, &[5; 1024]).await;

        // 2. try_read returns some data when the buffer has some
        assert_ready(buffer_stream.write(b"hello", None)).unwrap();
        let amount = assert_ready(buffer_stream.try_read(&mut buffer1, None)).unwrap();
        assert_eq!(amount, 5);
        assert_eq!(&buffer1[0..5], b"hello");

        // 3. try_read returns a short read when the buffer has partly wrapped
        assert_ready(buffer_stream.write(b"world", None)).unwrap();
        let amount = assert_ready(buffer_stream.try_read(&mut buffer1, None)).unwrap();
        assert_eq!(amount, 5);
        assert_eq!(&buffer1[0..5], b"world");

        // 4. read does not return until all the data has been read (need to cover partly wrapped case too)
        assert_ready(buffer_stream.write(b"hello", None)).unwrap();
        assert_ready(buffer_stream.write(b"world", None)).unwrap();
        let mut buffer = [0; 10];
        assert_ready(buffer_stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"helloworld");

        // 5. read and write to a closed stream return an error
        buffer_stream.shutdown().await.unwrap();
        let result = assert_ready(buffer_stream.read(&mut buffer, None));
        assert!(result.is_err());
        let result = assert_ready(buffer_stream.write(b"test", None));
        assert!(result.is_err());

        async fn shutdown_and_close(mut write_stream: impl AsyncStreamWrite) {
            write_stream.shutdown().await.unwrap();
            write_stream.close().await.unwrap();
        }

        shutdown_and_close(buffer_stream).await;
    }

    #[crate::test]
    async fn buffer_stream_split_test() {
        let buffer_stream = BufferStream::new();
        let (mut read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        // Test basic write to write stream and read from read stream
        assert_ready(write_stream.write(b"hello world", None)).unwrap();

        let mut buffer = [0u8; 11];
        assert_ready(read_stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"hello world");
    }

    #[crate::test]
    async fn buffer_read_stream_try_read_test() {
        let buffer_stream = BufferStream::new();
        let (mut read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        // Write data to write stream
        assert_ready(write_stream.write(b"test data", None)).unwrap();

        // Test try_read on read stream
        let mut buffer = [0u8; 5];
        let amount = assert_ready(read_stream.try_read(&mut buffer, None)).unwrap();
        assert_eq!(amount, 5);
        assert_eq!(&buffer, b"test ");

        // Read remaining data
        let mut remaining = [0u8; 4];
        let remaining_amount = assert_ready(read_stream.try_read(&mut remaining, None)).unwrap();
        assert_eq!(remaining_amount, 4);
        assert_eq!(&remaining, b"data");
    }

    #[crate::test]
    async fn buffer_read_stream_read_test() {
        let buffer_stream = BufferStream::new();
        let (mut read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        // Test reading exact amount
        assert_ready(write_stream.write(b"exact", None)).unwrap();
        let mut buffer = [0u8; 5];
        assert_ready(read_stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"exact");

        // Test reading with concurrent writes
        let write_task = {
            let mut write_stream = write_stream;
            crate::operations::spawn_task(async move {
                write_stream.write(b"part1", None).await.unwrap();
                write_stream.write(b"part2", None).await.unwrap();
                write_stream
            })
        };

        let mut large_buffer = [0u8; 10];
        expect_progress(read_stream.read(&mut large_buffer, None))
            .await
            .unwrap();
        assert_eq!(&large_buffer, b"part1part2");

        expect_progress(write_task).await.unwrap();
    }

    #[crate::test]
    async fn buffer_write_stream_write_test() {
        let buffer_stream = BufferStream::new();
        let (read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        let read_task = {
            let mut read_stream = read_stream;
            crate::operations::spawn_task(async move {
                // Read back small and medium text
                let mut buffer1 = [0u8; 24];
                expect_progress(read_stream.read(&mut buffer1, None))
                    .await
                    .unwrap();

                // Read back large data in chunks
                let mut large_buffer = Vec::new();
                let mut temp_buffer = [0u8; 1024];
                for _ in 0..2 {
                    expect_progress(read_stream.read(&mut temp_buffer, None))
                        .await
                        .unwrap();
                    large_buffer.extend_from_slice(&temp_buffer);
                }
                (buffer1, large_buffer)
            })
        };

        // Test writing various sizes
        assert_ready(write_stream.write(b"small", None)).unwrap();
        assert_ready(write_stream.write(b" medium sized text ", None)).unwrap();

        // Test writing large data that exceeds internal buffer
        let large_data = [42u8; 2048];
        expect_progress(write_stream.write(&large_data, None))
            .await
            .unwrap();

        let (buffer1, buffer2) = expect_progress(read_task).await.unwrap();
        assert_eq!(&buffer1, b"small medium sized text ");
        assert_eq!(&buffer2, &large_data);
    }

    #[crate::test]
    async fn buffer_write_stream_shutdown_test() {
        let buffer_stream = BufferStream::new();
        let (mut read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        // Write some data before shutdown
        assert_ready(write_stream.write(b"before shutdown", None)).unwrap();

        // Shutdown write stream
        write_stream.shutdown().await.unwrap();

        // Should be able to read existing data
        let mut buffer = [0u8; 15];
        assert_ready(read_stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"before shutdown");

        // Writing after shutdown should fail
        let result = assert_ready(write_stream.write(b"after shutdown", None));
        assert!(result.is_err());

        // Reading after shutdown when no data is available should fail
        let mut empty_buffer = [0u8; 1];
        let result = assert_ready(read_stream.read(&mut empty_buffer, None));
        assert!(result.is_err());
    }

    #[crate::test]
    async fn buffer_write_stream_close_test() {
        let buffer_stream = BufferStream::new();
        let (mut read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        // Write some data before close
        assert_ready(write_stream.write(b"before close", None)).unwrap();

        // Close write stream
        write_stream.close().await.unwrap();

        // Should be able to read existing data
        let mut buffer = [0u8; 12];
        assert_ready(read_stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"before close");

        // Writing after close should fail
        let result = assert_ready(write_stream.write(b"after close", None));
        assert!(result.is_err());

        // Reading after close when no data is available should fail
        let mut empty_buffer = [0u8; 1];
        let result = assert_ready(read_stream.read(&mut empty_buffer, None));
        assert!(result.is_err());
    }

    #[crate::test]
    async fn buffer_split_streams_concurrent_operations_test() {
        let buffer_stream = BufferStream::new();
        let (read_stream, write_stream) = buffer_stream.split().await.unwrap();

        let read_task = {
            let mut read_stream = read_stream;
            crate::operations::spawn_task(async move {
                let mut result = Vec::new();
                let mut buffer = [0u8; 10];

                // Read three chunks
                for _ in 0..3 {
                    expect_progress(read_stream.read(&mut buffer, None))
                        .await
                        .unwrap();
                    result.extend_from_slice(&buffer);
                }
                result
            })
        };

        let write_task = {
            let mut write_stream = write_stream;
            crate::operations::spawn_task(async move {
                write_stream.write(b"chunk1____", None).await.unwrap();
                write_stream.write(b"chunk2____", None).await.unwrap();
                write_stream.write(b"chunk3____", None).await.unwrap();
                write_stream.shutdown().await.unwrap();
            })
        };

        let read_result = expect_progress(read_task).await.unwrap();
        expect_progress(write_task).await.unwrap();

        assert_eq!(&read_result, b"chunk1____chunk2____chunk3____");
    }

    #[crate::test]
    async fn buffer_split_streams_partial_reads_test() {
        let buffer_stream = BufferStream::new();
        let (mut read_stream, mut write_stream) = buffer_stream.split().await.unwrap();

        // Write data in chunks
        assert_ready(write_stream.write(b"abcdefgh", None)).unwrap();

        // Read partial data with try_read
        let mut buffer1 = [0u8; 3];
        let amount1 = assert_ready(read_stream.try_read(&mut buffer1, None)).unwrap();
        assert_eq!(amount1, 3);
        assert_eq!(&buffer1, b"abc");

        let mut buffer2 = [0u8; 2];
        let amount2 = assert_ready(read_stream.try_read(&mut buffer2, None)).unwrap();
        assert_eq!(amount2, 2);
        assert_eq!(&buffer2, b"de");

        // Read remaining with exact read
        let mut buffer3 = [0u8; 3];
        assert_ready(read_stream.read(&mut buffer3, None)).unwrap();
        assert_eq!(&buffer3, b"fgh");
    }

    #[crate::test]
    async fn buffer_pipe_split_test() {
        let (pipe1, pipe2) = BufferPipe::new();
        let (mut read_stream, mut write_stream) = pipe1.split().await.unwrap();

        // Write data using the write stream from split
        assert_ready(write_stream.write(b"pipe data", None)).unwrap();

        // The other pipe should be able to read this data
        let mut buffer = [0u8; 9];
        let (mut other_read, mut other_write) = pipe2.split().await.unwrap();
        assert_ready(other_read.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"pipe data");

        // Write from the other direction
        assert_ready(other_write.write(b"reverse", None)).unwrap();

        // Read from the original read stream
        let mut reverse_buffer = [0u8; 7];
        assert_ready(read_stream.read(&mut reverse_buffer, None)).unwrap();
        assert_eq!(&reverse_buffer, b"reverse");
    }

    #[crate::test]
    async fn buffer_pipe_try_read_test() {
        let (mut pipe1, mut pipe2) = BufferPipe::new();

        // Write data to pipe2
        assert_ready(pipe2.write(b"test data for try_read", None)).unwrap();

        // Use try_read on pipe1 to read partial data
        let mut buffer1 = [0u8; 4];
        let amount1 = assert_ready(pipe1.try_read(&mut buffer1, None)).unwrap();
        assert_eq!(amount1, 4);
        assert_eq!(&buffer1, b"test");

        // Read remaining data with another try_read
        let mut buffer2 = [0u8; 18];
        let amount2 = assert_ready(pipe1.try_read(&mut buffer2, None)).unwrap();
        assert_eq!(amount2, 18);
        assert_eq!(&buffer2, b" data for try_read");
    }

    #[crate::test]
    async fn buffer_pipe_read_test() {
        let (mut pipe1, mut pipe2) = BufferPipe::new();

        // Test reading exact amount
        assert_ready(pipe2.write(b"exact", None)).unwrap();
        let mut buffer = [0u8; 5];
        assert_ready(pipe1.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"exact");

        // Test reading with concurrent writes
        let write_task = {
            let mut pipe2 = pipe2;
            crate::operations::spawn_task(async move {
                pipe2.write(b"hello", None).await.unwrap();
                pipe2.write(b"world", None).await.unwrap();
                pipe2
            })
        };

        let mut large_buffer = [0u8; 10];
        expect_progress(pipe1.read(&mut large_buffer, None))
            .await
            .unwrap();
        assert_eq!(&large_buffer, b"helloworld");

        expect_progress(write_task).await.unwrap();
    }

    #[crate::test]
    async fn buffer_pipe_write_test() {
        let (mut pipe1, pipe2) = BufferPipe::new();

        // Test writing various sizes
        assert_ready(pipe1.write(b"small", None)).unwrap();
        assert_ready(pipe1.write(b" medium sized text ", None)).unwrap();

        // Test writing large data that exceeds internal buffer
        let large_data = [42u8; 2048];

        let read_task = {
            let mut pipe2 = pipe2;
            crate::operations::spawn_task(async move {
                // Read back small and medium text
                let mut buffer1 = [0u8; 24];
                expect_progress(pipe2.read(&mut buffer1, None))
                    .await
                    .unwrap();

                // Read back large data in chunks
                let mut large_buffer = Vec::new();
                let mut temp_buffer = [0u8; 1024];
                for _ in 0..2 {
                    expect_progress(pipe2.read(&mut temp_buffer, None))
                        .await
                        .unwrap();
                    large_buffer.extend_from_slice(&temp_buffer);
                }
                (buffer1, large_buffer)
            })
        };

        expect_progress(pipe1.write(&large_data, None))
            .await
            .unwrap();

        let (buffer1, buffer2) = expect_progress(read_task).await.unwrap();
        assert_eq!(&buffer1, b"small medium sized text ");
        assert_eq!(&buffer2, &large_data);
    }

    #[crate::test]
    async fn buffer_pipe_shutdown_test() {
        let (mut pipe1, mut pipe2) = BufferPipe::new();

        // Write some data before shutdown
        assert_ready(pipe1.write(b"before shutdown", None)).unwrap();

        // Shutdown pipe1
        pipe1.shutdown().await.unwrap();

        // Should be able to read existing data from pipe2
        let mut buffer = [0u8; 15];
        assert_ready(pipe2.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"before shutdown");

        // Writing after shutdown should fail
        let result = assert_ready(pipe1.write(b"after shutdown", None));
        assert!(result.is_err());

        // Reading after shutdown when no data is available should fail
        let mut empty_buffer = [0u8; 1];
        let result = assert_ready(pipe2.read(&mut empty_buffer, None));
        assert!(result.is_err());
    }

    #[crate::test]
    async fn buffer_pipe_close_test() {
        let (mut pipe1, mut pipe2) = BufferPipe::new();

        // Write some data before close
        assert_ready(pipe1.write(b"before close", None)).unwrap();

        // Close pipe1
        pipe1.close().await.unwrap();

        // Should be able to read existing data from pipe2
        let mut buffer = [0u8; 12];
        assert_ready(pipe2.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"before close");

        // Writing after close should fail
        let result = assert_ready(pipe1.write(b"after close", None));
        assert!(result.is_err());

        // Reading after close when no data is available should fail
        let mut empty_buffer = [0u8; 1];
        let result = assert_ready(pipe2.read(&mut empty_buffer, None));
        assert!(result.is_err());
    }

    #[crate::test]
    async fn buffer_stream_default_test() {
        let stream = BufferStream::default();

        // Test that default stream works like a new stream
        assert_ready(stream.write(b"default test", None)).unwrap();

        let mut buffer = [0u8; 12];
        assert_ready(stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"default test");
    }

    #[crate::test]
    async fn buffer_stream_shutdown_test() {
        let mut buffer_stream = BufferStream::new();

        // Write some data before shutdown
        assert_ready(buffer_stream.write(b"before shutdown", None)).unwrap();

        // Shutdown the stream
        AsyncStreamWrite::shutdown(&mut buffer_stream)
            .await
            .unwrap();

        // Should be able to read existing data
        let mut buffer = [0u8; 15];
        assert_eq!(
            assert_ready(AsyncStreamRead::try_read(
                &mut buffer_stream,
                &mut buffer,
                None
            )),
            Ok(15)
        );
        assert_eq!(&buffer, b"before shutdown");

        // Writing after shutdown should fail
        let result = assert_ready(buffer_stream.write(b"after shutdown", None));
        assert!(result.is_err());

        // Reading after shutdown when no data is available should fail
        let mut empty_buffer = [0u8; 1];
        let result = assert_ready(buffer_stream.read(&mut empty_buffer, None));
        assert!(result.is_err());

        // try_read returns EOF after the buffered data is drained.
        let result = assert_ready(buffer_stream.try_read(&mut empty_buffer, None));
        assert_eq!(Ok(0), result);
    }

    #[crate::test]
    async fn buffer_stream_close_test() {
        let mut buffer_stream = BufferStream::new();

        // Write some data before close
        assert_ready(buffer_stream.write(b"before close", None)).unwrap();

        // Close the stream
        AsyncStreamWrite::close(&mut buffer_stream).await.unwrap();

        // Should be able to read existing data
        let mut buffer = [0u8; 12];
        assert_ready(buffer_stream.read(&mut buffer, None)).unwrap();
        assert_eq!(&buffer, b"before close");

        // Writing after close should fail
        let result = assert_ready(buffer_stream.write(b"after close", None));
        assert!(result.is_err());

        // Reading after close when no data is available should fail
        let mut empty_buffer = [0u8; 1];
        let result = assert_ready(buffer_stream.read(&mut empty_buffer, None));
        assert!(result.is_err());

        // try_read returns EOF after the buffered data is drained.
        let result = assert_ready(buffer_stream.try_read(&mut empty_buffer, None));
        assert_eq!(Ok(0), result);
    }
}
