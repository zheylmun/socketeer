//! The client's socket, which records when it last heard the peer: when it
//! read anything from it, so a peer still sending a frame counts as heard
//! before the frame is complete, or when the peer took bytes a blocked write
//! was waiting to send, which a link that has gone half-open never does.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::task::coop::has_budget_remaining;
use tokio::time::Instant;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls,
    tungstenite::{self, client::IntoClientRequest, error::UrlError, handshake::client::Response},
};

/// The client's WebSocket.
pub(crate) type ClientSocket = WebSocketStream<MaybeTlsStream<Stamped<TcpStream>>>;

/// When a [`Stamped`] socket last heard the peer.
#[derive(Debug)]
pub(crate) struct LastHeard {
    origin: Instant,
    /// Nanoseconds from `origin` to the last time the peer was heard.
    since_origin: AtomicU64,
}

impl LastHeard {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            since_origin: AtomicU64::new(0),
        }
    }

    fn stamp(&self) {
        let nanos = u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.since_origin.store(nanos, Ordering::Relaxed);
    }

    /// When the socket last heard the peer, or was opened.
    pub(crate) fn get(&self) -> Instant {
        self.origin + Duration::from_nanos(self.since_origin.load(Ordering::Relaxed))
    }
}

/// A socket that stamps a [`LastHeard`] whenever a read returns bytes, or a
/// write that found the send buffer full makes progress.
#[derive(Debug)]
pub(crate) struct Stamped<S> {
    inner: S,
    last_heard: Arc<LastHeard>,
    /// The last write found the send buffer full.
    write_blocked: bool,
}

impl<S> Stamped<S> {
    /// Note a write's outcome: progress after the send buffer was full means
    /// the peer took bytes, so it is heard. A write that was pending with the
    /// task's budget spent was suspended by the scheduler, not by a full send
    /// buffer, so `had_budget` false leaves the buffer's state as it was.
    fn wrote(&mut self, poll: &Poll<io::Result<usize>>, had_budget: bool) {
        match poll {
            Poll::Pending if had_budget => self.write_blocked = true,
            Poll::Pending => {}
            Poll::Ready(Ok(written)) if *written > 0 && self.write_blocked => {
                self.write_blocked = false;
                self.last_heard.stamp();
            }
            Poll::Ready(_) => self.write_blocked = false,
        }
    }
}

impl<S: AsyncWrite + Unpin> Stamped<S> {
    /// Run a write on the inner socket and note its outcome.
    fn write_noted(
        &mut self,
        write: impl FnOnce(Pin<&mut S>) -> Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        let had_budget = has_budget_remaining();
        let poll = write(Pin::new(&mut self.inner));
        self.wrote(&poll, had_budget);
        poll
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Stamped<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.last_heard.stamp();
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Stamped<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write_noted(|inner| inner.poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.write_noted(|inner| inner.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Connect to `request`'s host as `tokio_tungstenite::connect_async` does,
/// over a [`Stamped`] socket, and return the socket's [`LastHeard`] with it.
pub(crate) async fn connect(
    request: impl IntoClientRequest,
) -> Result<(ClientSocket, Response, Arc<LastHeard>), tungstenite::Error> {
    let request = request.into_client_request()?;
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or(tungstenite::Error::Url(UrlError::NoHostName))?;
    let port = uri
        .port_u16()
        .or_else(|| match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(tungstenite::Error::Url(UrlError::UnsupportedUrlScheme))?;
    let tcp = TcpStream::connect(format!("{host}:{port}")).await?;
    let last_heard = Arc::new(LastHeard::new());
    let socket = Stamped {
        inner: tcp,
        last_heard: Arc::clone(&last_heard),
        write_blocked: false,
    };
    let (socket, response) = client_async_tls(request, socket).await?;
    Ok((socket, response, last_heard))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A write that tokio's cooperative budget suspends has not found the
    /// send buffer full: the peer must not count as heard when the next
    /// write goes through. Here the peer never reads, and a few hundred
    /// bytes fill no send buffer, so nothing shows the peer took bytes.
    #[tokio::test]
    async fn a_budget_suspended_write_is_not_the_peer_heard() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (_peer_never_reads, _) = accepted.unwrap();
        let last_heard = Arc::new(LastHeard::new());
        let mut socket = Stamped {
            inner: client.unwrap(),
            last_heard: Arc::clone(&last_heard),
            write_blocked: false,
        };
        let opened = last_heard.get();
        tokio::time::sleep(Duration::from_millis(20)).await;
        // 300 one-byte writes in one task poll: tokio's budget of 128
        // suspends one with a Pending although the send buffer has room.
        for _ in 0..300 {
            socket.write_all(b"x").await.unwrap();
        }
        assert_eq!(
            last_heard.get(),
            opened,
            "300 bytes to a peer that never reads stamped it heard {:?} after it opened",
            last_heard.get() - opened
        );
    }
}
