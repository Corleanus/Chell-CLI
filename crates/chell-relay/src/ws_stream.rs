//! WebSocket ↔ AsyncRead + AsyncWrite adapter.
//!
//! Wraps a `tokio-tungstenite` WebSocket connection in a byte-stream interface
//! that `russh` can use as its transport. SSH protocol bytes flow inside
//! WebSocket binary frames.

use futures_util::{SinkExt, StreamExt};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Byte-stream adapter over a WebSocket connection.
///
/// Spawns a background task that reads WebSocket frames and feeds raw bytes
/// into an `mpsc` channel.  `AsyncRead` drains the channel; `AsyncWrite`
/// sends binary frames on the WebSocket.
pub struct WebSocketStream {
    /// Receives raw bytes extracted from incoming binary frames.
    rx: mpsc::Receiver<Vec<u8>>,
    /// Partial buffer from the last `rx.recv()` that wasn't fully consumed.
    pending: Vec<u8>,
    /// Offset into `pending`.
    offset: usize,
    /// Sender half of the WebSocket (wrapped in an `Option` so we can take it).
    ws_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

impl WebSocketStream {
    /// Create a new adapter from a `tokio-tungstenite` WebSocket stream.
    ///
    /// `S` is typically `WebSocketStream<MaybeTlsStream<TcpStream>>` from
    /// `tokio-tungstenite::connect_async`.
    pub fn new<S>(ws: S) -> Self
    where
        S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
            + Send
            + 'static,
    {
        let (mut ws_sink, mut ws_stream) = ws.split();
        let (byte_tx, byte_rx) = mpsc::channel::<Vec<u8>>(64);
        let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        // Reader task: WebSocket frames → byte channel
        tokio::spawn(async move {
            while let Some(msg) = ws_stream.next().await {
                match msg {
                    Ok(Message::Binary(data)) => {
                        if byte_tx.send(data.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {} // ignore text, ping, pong
                }
            }
        });

        // Writer task: byte channel → WebSocket frames
        tokio::spawn(async move {
            while let Some(data) = frame_rx.recv().await {
                if ws_sink.send(Message::Binary(data.into())).await.is_err() {
                    break;
                }
            }
        });

        Self {
            rx: byte_rx,
            pending: Vec::new(),
            offset: 0,
            ws_tx: Some(frame_tx),
        }
    }
}

impl AsyncRead for WebSocketStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // Drain any leftover bytes from a previous frame.
        if self.offset < self.pending.len() {
            let remaining = &self.pending[self.offset..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.offset += n;
            if self.offset >= self.pending.len() {
                self.pending.clear();
                self.offset = 0;
            }
            return Poll::Ready(Ok(()));
        }

        // Try to receive the next chunk from the WebSocket reader.
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(data)) => {
                let n = data.len().min(buf.remaining());
                buf.put_slice(&data[..n]);
                if n < data.len() {
                    self.pending = data;
                    self.offset = n;
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(None) => {
                // Channel closed → EOF
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for WebSocketStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Some(ref tx) = self.ws_tx {
            match tx.send(buf.to_vec()) {
                Ok(()) => Poll::Ready(Ok(buf.len())),
                Err(_) => Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "WebSocket writer closed",
                ))),
            }
        } else {
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WebSocket writer not available",
            )))
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.ws_tx.take();
        Poll::Ready(Ok(()))
    }
}
