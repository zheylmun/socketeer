//! The client's socket, which records when it last heard the peer: when it
//! read anything from it, so a peer still sending a frame counts as heard
//! before the frame is complete.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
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

/// A socket that stamps a [`LastHeard`] whenever a read returns bytes.
#[derive(Debug)]
pub(crate) struct Stamped<S> {
    inner: S,
    last_heard: Arc<LastHeard>,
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
        Pin::new(&mut self.inner).poll_write(cx, buf)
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
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Connect to `request`'s host as `tokio_tungstenite::connect_async` does,
/// over a [`Stamped`] socket, and return the socket's [`LastHeard`] with it.
/// With `unacknowledged` (from [`kernel_bound`]), the kernel fails the
/// socket once written data has gone that long unacknowledged.
pub(crate) async fn connect(
    request: impl IntoClientRequest,
    unacknowledged: Option<Duration>,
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
    bound_unacknowledged(&tcp, unacknowledged)?;
    let last_heard = Arc::new(LastHeard::new());
    let socket = Stamped {
        inner: tcp,
        last_heard: Arc::clone(&last_heard),
    };
    let (socket, response) = client_async_tls(request, socket).await?;
    Ok((socket, response, last_heard))
}

/// The bound [`connect`] has the kernel put on unacknowledged writes for a
/// keepalive `timeout`, so a socket time-out is that bound passing: on Linux,
/// the timeout as `TCP_USER_TIMEOUT` takes it, at least a millisecond (0
/// would mean the system default), or none above the `i32::MAX` milliseconds
/// the kernel accepts. Elsewhere none.
pub(crate) fn kernel_bound(timeout: Option<Duration>) -> Option<Duration> {
    const MOST: Duration = Duration::from_millis(i32::MAX.unsigned_abs() as u64);
    timeout
        .filter(|timeout| cfg!(target_os = "linux") && *timeout <= MOST)
        .map(|timeout| timeout.max(Duration::from_millis(1)))
}

/// Have the kernel fail `tcp` once written data has gone `bound`
/// unacknowledged: `TCP_USER_TIMEOUT`, on Linux.
#[cfg(target_os = "linux")]
fn bound_unacknowledged(tcp: &TcpStream, bound: Option<Duration>) -> io::Result<()> {
    match bound {
        Some(bound) => socket2::SockRef::from(tcp).set_tcp_user_timeout(Some(bound)),
        None => Ok(()),
    }
}

/// Elsewhere the OS's own retransmission limit bounds it.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
fn bound_unacknowledged(_tcp: &TcpStream, _bound: Option<Duration>) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_kernel_bounds_unacknowledged_writes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, _accepted) = tokio::join!(TcpStream::connect(address), listener.accept());
        let client = client.unwrap();
        bound_unacknowledged(&client, Some(Duration::from_millis(1500))).unwrap();
        let set = socket2::SockRef::from(&client).tcp_user_timeout().unwrap();
        assert_eq!(set, Some(Duration::from_millis(1500)));
    }
}

#[cfg(test)]
mod kernel_bound_tests {
    use super::*;

    #[test]
    fn the_kernel_bound_is_the_timeout_within_what_the_kernel_takes() {
        let linux = |bound: Option<Duration>| bound.filter(|_| cfg!(target_os = "linux"));
        let most = Duration::from_millis(i32::MAX.unsigned_abs().into());
        assert_eq!(kernel_bound(None), None);
        assert_eq!(
            kernel_bound(Some(Duration::from_secs(3))),
            linux(Some(Duration::from_secs(3)))
        );
        assert_eq!(kernel_bound(Some(most)), linux(Some(most)));
        assert_eq!(kernel_bound(Some(most + Duration::from_millis(1))), None);
        assert_eq!(kernel_bound(Some(Duration::MAX)), None);
        assert_eq!(
            kernel_bound(Some(Duration::from_micros(10))),
            linux(Some(Duration::from_millis(1)))
        );
    }
}
