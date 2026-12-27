//! A pair of HTTP/2 bodies. Returning receive credit only for bytes handed to the consumer
//! keeps a stalled watch or terminal from filling the connection. A reply frame has a length
//! and one result bit, so a refusal cannot be mistaken for a successful response.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use bytes::{Buf as _, Bytes, BytesMut};
use h2::{RecvStream, SendStream};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};

use super::invalid_data;

/// Maximum encoded JSON message size, in bytes. Raw streams use the flow windows alone.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

// A plan and its preflight response can each occupy a full frame. A resumed
// publication also carries refreshed exclusions and the per-path stage proofs.
// Keep a separate aggregate bound without enlarging the normal frame limit.
const MAX_PUBLICATION_BYTES: usize = 16 * MAX_FRAME_BYTES;

const FAILURE: u32 = 1 << 31;
const WRITE_CHUNK: usize = 64 * 1024;

// A guest must echo this header before receiving a publisher's operation.
// An older runtime can refuse the stream without closing the channel.
pub(super) const PUBLISHER: &str = "sidekicks-publisher";
pub(super) const PUBLISHER_VERSION: &str = "1";

#[derive(Serialize, serde::Deserialize)]
pub(super) struct AwaitPublisher(pub u32);

impl super::Operation for AwaitPublisher {
    const SERVICE: &'static str = "await-publisher";
}

/// One bidirectional request. Each end may send framed JSON or transfer raw bytes.
#[derive(Debug)]
pub struct WslStream {
    receiver: WslReceiver,
    sender: WslSender,
}

/// The readable half, including any unfinished frame from a canceled read.
#[derive(Debug)]
pub struct WslReceiver {
    body: RecvStream,
    pending: Bytes,
    frame: BytesMut,
}

/// The writable half. A canceled write may have transferred part of its frame.
#[derive(Debug)]
pub struct WslSender {
    output: Arc<Mutex<Output>>,
}

#[derive(Debug)]
struct Output {
    body: SendStream<Bytes>,
    has_written: bool,
    is_closed: bool,
}

impl WslStream {
    pub(super) fn id(&self) -> u32 {
        self.receiver.body.stream_id().as_u32()
    }

    pub(super) fn new(reader: RecvStream, writer: SendStream<Bytes>) -> Self {
        Self {
            receiver: WslReceiver {
                body: reader,
                pending: Bytes::new(),
                frame: BytesMut::new(),
            },
            sender: WslSender {
                output: Arc::new(Mutex::new(Output {
                    body: writer,
                    has_written: false,
                    is_closed: false,
                })),
            },
        }
    }

    /// Takes the independent reader and writer for concurrent traffic.
    pub fn split(self) -> (WslReceiver, WslSender) {
        (self.receiver, self.sender)
    }

    /// Sends one JSON frame. Fails for an oversized frame or a closed stream.
    pub async fn reply(&mut self, value: &(impl Serialize + ?Sized)) -> io::Result<()> {
        self.sender.reply(value).await
    }

    /// Finish a write after its last host check. A response that failed to encode
    /// sent no bytes, so it can report a bounded refusal. Never retry a transport error.
    pub async fn finish_write<Q: Serialize, T: Serialize>(
        &mut self,
        result: io::Result<T>,
    ) -> io::Result<()> {
        let finished =
            super::WriteStep::<Q, _>::Finished(result.map_err(|error| error.to_string()));
        let frame = encode(&finished, 0).or_else(|error| {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the distribution's final write result could not be encoded"
            );
            encode(
                &super::WriteStep::<(), ()>::Finished(Err(
                    "the write response could not be encoded".to_owned(),
                )),
                0,
            )
        })?;
        self.sender.write_all(&frame.0).await
    }

    /// Reads a JSON frame or the peer's error. Canceling the read preserves its partial frame.
    pub async fn read_reply<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        self.receiver.read_reply().await
    }

    pub(super) async fn send_publication(&mut self, value: &impl Serialize) -> io::Result<()> {
        let mut message = Frame::<MAX_PUBLICATION_BYTES>(Vec::new());
        serde_json::to_writer(&mut message, value).map_err(invalid_data)?;
        self.reply(&message.0.len()).await?;
        for chunk in message.0.chunks(MAX_FRAME_BYTES) {
            self.reply_bytes(chunk).await?;
        }
        Ok(())
    }

    /// Read a publisher's entire proposal before dispatching any file work.
    /// Refuse an oversized, truncated, stalled or incorrectly framed transfer.
    pub async fn read_publication<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        let message = tokio::time::timeout(super::CALL_DEADLINE, async {
            let size: usize = self.read_reply().await?;
            if size > MAX_PUBLICATION_BYTES {
                return Err(invalid_data("the publication exceeds its size limit"));
            }
            let mut message = Vec::new();
            while message.len() < size {
                let chunk = self.read_bytes_reply().await?;
                if chunk.len() != (size - message.len()).min(MAX_FRAME_BYTES) {
                    return Err(invalid_data("unexpected publication chunk length"));
                }
                message.extend_from_slice(&chunk);
            }
            Ok(message)
        })
        .await??;
        serde_json::from_slice(&message).map_err(invalid_data)
    }

    /// Send one bounded binary reply. Discard the stream on error or cancellation
    /// because a stalled transfer may have sent only part of the reply.
    pub async fn reply_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        check_size(bytes.len())?;
        tokio::time::timeout(super::CALL_DEADLINE, async {
            self.reply(&bytes.len()).await?;
            self.write_all(bytes).await
        })
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
    }

    /// Read one bounded binary reply. Discard the stream on error or cancellation,
    /// including a timeout, failed frame or short read.
    pub async fn read_bytes_reply(&mut self) -> io::Result<Bytes> {
        tokio::time::timeout(super::CALL_DEADLINE, async {
            let length = check_size(self.read_reply().await?)?;
            let mut bytes = vec![0; length];
            self.read_exact(&mut bytes).await?;
            Ok(bytes.into())
        })
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
    }

    // Held until the guest operation returns so an early failure can still reach the caller.
    pub(super) fn completion(&self) -> WslSender {
        WslSender {
            output: Arc::clone(&self.sender.output),
        }
    }
}

impl WslReceiver {
    /// Reads one JSON frame. Retry after cancellation resumes at the same byte.
    pub async fn read_reply<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        self.read_completed_reply(&mut false).await
    }

    // The guest finished even if it returned a failure frame or decoding fails.
    pub(super) async fn read_completed_reply<T: DeserializeOwned>(
        &mut self,
        received: &mut bool,
    ) -> io::Result<T> {
        self.fill(size_of::<u32>()).await?;
        let length = self.frame.as_ref().get_u32();
        let size = frame_size(length)?;
        self.fill(size + size_of::<u32>()).await?;
        let mut frame = self.frame.split();
        *received = true;
        frame.advance(size_of::<u32>());
        decode(length, &frame)
    }

    async fn fill(&mut self, size: usize) -> io::Result<()> {
        while self.frame.len() < size {
            let wanted = size - self.frame.len();
            let chunk = poll_fn(|context| self.next_chunk(context, wanted)).await?;
            if chunk.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.frame.extend_from_slice(&chunk);
        }
        Ok(())
    }

    fn next_chunk(&mut self, context: &mut Context<'_>, limit: usize) -> Poll<io::Result<Bytes>> {
        while self.pending.is_empty() {
            let Some(chunk) = ready!(self.body.poll_data(context)) else {
                return Poll::Ready(Ok(Bytes::new()));
            };
            self.pending = chunk.map_err(io::Error::other)?;
        }
        let count = self.pending.len().min(limit);
        let chunk = self.pending.split_to(count);
        self.body
            .flow_control()
            .release_capacity(count)
            .map_err(io::Error::other)?;
        Poll::Ready(Ok(chunk))
    }
}

impl WslSender {
    /// Sends one JSON frame. Fails for an oversized frame or a closed stream.
    pub async fn reply(&mut self, value: &(impl Serialize + ?Sized)) -> io::Result<()> {
        write_frame(self, value).await
    }

    pub(super) async fn canceled(&self) -> io::Result<()> {
        poll_fn(|context| {
            let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
            output.body.poll_reset(context)
        })
        .await
        .map_err(io::Error::other)?;
        Ok(())
    }

    pub(super) async fn finish(mut self, result: io::Result<()>) -> io::Result<()> {
        if let Err(error) = result {
            {
                let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
                if output.has_written {
                    if !output.is_closed {
                        output.body.send_reset(h2::Reason::INTERNAL_ERROR);
                    }
                    return Err(error);
                }
            }
            write_with_flags(&mut self, &error.to_string(), FAILURE).await?;
        }
        self.shutdown().await
    }
}

/// Reads a complete frame on a pipe or distribution channel. Keep the read alive until it
/// completes or discard the stream. A failed or oversized frame returns an error.
pub async fn read_frame<T: DeserializeOwned>(
    input: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let length = input.read_u32().await?;
    let mut frame = vec![0; frame_size(length)?];
    input.read_exact(&mut frame).await?;
    decode(length, &frame)
}

fn frame_size(length: u32) -> io::Result<usize> {
    check_size((length & !FAILURE) as usize)
}

fn check_size(size: usize) -> io::Result<usize> {
    if size > MAX_FRAME_BYTES {
        return Err(invalid_data("the message exceeds its size limit"));
    }
    Ok(size)
}

fn decode<T: DeserializeOwned>(length: u32, frame: &[u8]) -> io::Result<T> {
    if length & FAILURE != 0 {
        let message: String = serde_json::from_slice(frame).map_err(invalid_data)?;
        return Err(io::Error::other(message));
    }
    serde_json::from_slice(frame).map_err(invalid_data)
}

/// Writes one bounded frame to a pipe or distribution channel. Discard the stream if
/// interrupted or if the write fails.
pub async fn write_frame(
    output: &mut (impl AsyncWrite + Unpin),
    value: &(impl Serialize + ?Sized),
) -> io::Result<()> {
    write_with_flags(output, value, 0).await
}

async fn write_with_flags(
    output: &mut (impl AsyncWrite + Unpin),
    value: &(impl Serialize + ?Sized),
    flags: u32,
) -> io::Result<()> {
    output.write_all(&encode(value, flags)?.0).await
}

fn encode(
    value: &(impl Serialize + ?Sized),
    flags: u32,
) -> io::Result<Frame<{ MAX_FRAME_BYTES + size_of::<u32>() }>> {
    let mut message = Frame(Vec::with_capacity(256));
    message.0.extend_from_slice(&[0; size_of::<u32>()]);
    serde_json::to_writer(&mut message, value).map_err(invalid_data)?;
    let length = u32::try_from(message.0.len() - size_of::<u32>()).map_err(invalid_data)?;
    message.0[..size_of::<u32>()].copy_from_slice(&(length | flags).to_be_bytes());
    Ok(message)
}

struct Frame<const LIMIT: usize>(Vec<u8>);

impl<const LIMIT: usize> io::Write for Frame<LIMIT> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > LIMIT - self.0.len() {
            return Err(invalid_data("the message exceeds its size limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsyncRead for WslReceiver {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let chunk = ready!(self.next_chunk(context, buffer.remaining()))?;
        buffer.put_slice(&chunk);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for WslSender {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        if output.is_closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let requested = bytes.len().min(WRITE_CHUNK);
        output.body.reserve_capacity(requested);
        while output.body.capacity() == 0 {
            ready!(output.body.poll_capacity(context))
                .ok_or(io::ErrorKind::BrokenPipe)?
                .map_err(io::Error::other)?;
        }
        let count = requested.min(output.body.capacity());
        output
            .body
            .send_data(Bytes::copy_from_slice(&bytes[..count]), false)
            .map_err(io::Error::other)?;
        output.has_written = true;
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Each write hands its bytes directly to the HTTP/2 connection task.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        if !output.is_closed {
            output
                .body
                .send_data(Bytes::new(), true)
                .map_err(io::Error::other)?;
            output.is_closed = true;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for WslStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().receiver).poll_read(context, buffer)
    }
}

impl AsyncWrite for WslStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().sender).poll_write(context, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().sender).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().sender).poll_shutdown(context)
    }
}
