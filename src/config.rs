use bytes::Bytes;
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http};
use url::Url;

use crate::{DataMessage, Error};

/// Configuration options for a WebSocket connection.
///
/// Controls HTTP headers on the upgrade request, keepalive behavior,
/// and other connection-level settings. Construct via
/// [`ConnectOptions::default`] or [`ConnectOptions::builder`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// Extra HTTP headers for the WebSocket upgrade request (e.g., cookies, auth tokens).
    pub(crate) extra_headers: http::HeaderMap,
    /// Keepalive settings; `None` disables keepalives.
    pub(crate) keepalive: Option<Keepalive>,
}

/// When to probe an idle connection, with what, and how long to wait for the
/// peer to answer. Set with [`ConnectOptionsBuilder::keepalive`].
///
/// Nothing is read from the peer while the receive buffer is full, with or
/// without keepalives, so a peer's Close is seen only once the consumer reads
/// again. Keepalives still go out meanwhile, so a peer that drops idle
/// connections keeps this one.
///
/// # Hearing the peer
///
/// The peer is heard whenever the socket reads any bytes from it: any frame,
/// not only a Pong, and any part of one still arriving. Outgoing traffic
/// does not count, nor does the peer taking it.
///
/// # Examples
///
/// ```
/// use socketeer::{ConnectOptions, DataMessage, Keepalive};
/// use std::time::Duration;
///
/// let options = ConnectOptions::builder()
///     .keepalive(
///         Keepalive::every(Duration::from_secs(10))
///             .message(DataMessage::text("tic").into())
///             .timeout(Duration::from_secs(30)),
///     )
///     .build();
/// # let _ = options;
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keepalive {
    pub(crate) interval: Duration,
    pub(crate) message: KeepaliveMessage,
    pub(crate) timeout: Option<Duration>,
}

impl Keepalive {
    /// The interval of [`Keepalive::default`], and so of
    /// [`ConnectOptions::default`].
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(2);

    /// Send a keepalive, a [`KeepaliveMessage::Ping`] unless [`Self::message`]
    /// replaces it, after `interval` with nothing
    /// [heard from the peer](Self#hearing-the-peer).
    ///
    /// # Arguments
    ///
    /// * `interval` - time with nothing heard from the peer before a
    ///   keepalive is sent; not zero. One too large for the clock to reach,
    ///   such as [`Duration::MAX`], never falls due, so no keepalive is sent.
    ///   Without a timeout, one that falls due also sets a close's reply
    ///   bound (see [`CLOSE_REPLY_TIMEOUT`](crate::CLOSE_REPLY_TIMEOUT)).
    ///
    /// # Panics
    ///
    /// If `interval` is zero, which would send keepalives back to back. To
    /// send none, use [`ConnectOptionsBuilder::no_keepalive`].
    #[must_use]
    pub fn every(interval: Duration) -> Self {
        assert!(!interval.is_zero(), "keepalive interval must be non-zero");
        Self {
            interval,
            message: KeepaliveMessage::Ping,
            timeout: None,
        }
    }

    /// Send `message` as the keepalive instead of a [`KeepaliveMessage::Ping`],
    /// for APIs that expect their own heartbeat, such as Interactive Brokers'
    /// literal text `tic` or a binary heartbeat in a msgpack protocol. With
    /// a [`Self::timeout`], an empty [`KeepaliveMessage::Ping`] goes with it,
    /// so the timeout does not depend on the peer replying to `message`.
    ///
    /// # Arguments
    ///
    /// * `message` - the frame sent as each keepalive.
    #[must_use]
    pub fn message(mut self, message: KeepaliveMessage) -> Self {
        self.message = message;
        self
    }

    /// End the connection, with
    /// [`CloseReason::KeepaliveTimeout`](crate::CloseReason::KeepaliveTimeout),
    /// once the peer has been silent too long: a peer
    /// [last heard](Self#hearing-the-peer) at `t` is ended by about `t` + the
    /// [`Self::every`] interval + `timeout`. Without a timeout, a silent peer
    /// is never detected.
    ///
    /// A message that takes longer than `timeout` to arrive therefore does
    /// not end the connection, and a dead peer is ended within the same
    /// bound.
    ///
    /// While a socket write waits for room in the send buffer, the bound is
    /// held still: a keepalive cannot go out, and the peer may be busy
    /// taking the write. On Linux the kernel ends a write the peer takes
    /// none of for `timeout` (`TCP_USER_TIMEOUT`, at least a millisecond, and
    /// not set for a `timeout` above `i32::MAX` milliseconds, about 24.8
    /// days), with
    /// [`CloseReason::KeepaliveTimeout`](crate::CloseReason::KeepaliveTimeout):
    /// a dead link, and also a live peer that stops reading, so its receive
    /// window stays shut that long. For a peer that may pause reading while
    /// you upload, set `timeout` above the longest pause. Elsewhere the
    /// operating system's own retransmission limit ends a dead link, which
    /// can take minutes, with
    /// [`CloseReason::Socket`](crate::CloseReason::Socket), and a peer that
    /// stops reading keeps the connection while the write waits.
    ///
    /// The bound is suspended while the receive buffer is full, since the
    /// connection is not read then: once reading resumes the peer has
    /// `timeout` again, so a slow consumer is not taken for a dead peer.
    ///
    /// The bound starts once connecting returns. The TCP connect, the
    /// WebSocket upgrade and
    /// [`ConnectionHandler::on_connected`](crate::ConnectionHandler::on_connected)
    /// are not covered, except that on Linux the kernel's bound on
    /// unacknowledged writes holds from the TCP connect on: the upgrade then
    /// fails with [`Error::Connect`](crate::Error::Connect), and a handshake
    /// write with [`CloseReason::KeepaliveTimeout`](crate::CloseReason::KeepaliveTimeout)
    /// (see [`HandshakeContext`](crate::HandshakeContext)). Where a
    /// half-open link must not hang them, wrap
    /// [`Socketeer::connect_with`](crate::Socketeer::connect_with) or
    /// [`Socketeer::reconnect`](crate::Socketeer::reconnect) in
    /// [`tokio::time::timeout`].
    ///
    /// # Arguments
    ///
    /// * `timeout` - how long the peer may stay silent after a keepalive; not
    ///   zero. One too large for the clock to reach, such as [`Duration::MAX`],
    ///   never falls due, so no peer is ended. It counts from a keepalive, so
    ///   with a [`Self::every`] interval that never falls due, no peer is
    ///   ended either. One that falls due is also a close's reply bound (see
    ///   [`CLOSE_REPLY_TIMEOUT`](crate::CLOSE_REPLY_TIMEOUT)).
    ///
    /// # Panics
    ///
    /// If `timeout` is zero, which would end every connection at its first
    /// keepalive, before the peer could answer.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        assert!(!timeout.is_zero(), "keepalive timeout must be non-zero");
        self.timeout = Some(timeout);
        self
    }
}

/// The frame a [`Keepalive`] sends, set with [`Keepalive::message`]. None of
/// them closes the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeepaliveMessage {
    /// An empty WebSocket Ping, which the peer answers with a Pong; what
    /// [`Keepalive::every`] sends unless [`Keepalive::message`] replaces it.
    Ping,
    /// A data frame, Text or Binary.
    Data(DataMessage),
}

impl From<DataMessage> for KeepaliveMessage {
    fn from(message: DataMessage) -> Self {
        Self::Data(message)
    }
}

impl KeepaliveMessage {
    /// The frame to send.
    pub(crate) fn to_message(&self) -> Message {
        match self {
            Self::Ping => Message::Ping(Bytes::new()),
            Self::Data(message) => Message::from(message.clone()),
        }
    }
}

impl Default for Keepalive {
    /// A [`KeepaliveMessage::Ping`] after [`Keepalive::DEFAULT_INTERVAL`] with
    /// nothing heard from the peer, with no timeout.
    fn default() -> Self {
        Self::every(Self::DEFAULT_INTERVAL)
    }
}

impl Default for ConnectOptions {
    /// No extra headers, and the [`Keepalive::default`] keepalive.
    fn default() -> Self {
        Self {
            extra_headers: http::HeaderMap::new(),
            keepalive: Some(Keepalive::default()),
        }
    }
}

impl ConnectOptions {
    /// Start building a [`ConnectOptions`] from the defaults.
    #[must_use]
    pub fn builder() -> ConnectOptionsBuilder {
        ConnectOptionsBuilder {
            options: ConnectOptions::default(),
        }
    }

    /// Build an HTTP request from the URL and configured headers.
    ///
    /// Uses tungstenite's `IntoClientRequest` to generate a properly formed
    /// WebSocket upgrade request, then appends any extra headers.
    pub(crate) fn build_request(&self, url: &Url) -> Result<http::Request<()>, Error> {
        let mut request = url.as_str().into_client_request().map_err(Error::Connect)?;
        for (key, value) in &self.extra_headers {
            request.headers_mut().insert(key, value.clone());
        }
        Ok(request)
    }
}

/// Builder for [`ConnectOptions`]. Obtain one with [`ConnectOptions::builder`],
/// chain setters, and finish with [`ConnectOptionsBuilder::build`].
#[derive(Clone, Debug)]
pub struct ConnectOptionsBuilder {
    options: ConnectOptions,
}

impl ConnectOptionsBuilder {
    /// Set the keepalive, replacing the one set before (by default,
    /// [`Keepalive::default`]) or an earlier [`Self::no_keepalive`].
    ///
    /// # Arguments
    ///
    /// * `keepalive` - the [`Keepalive`] to use.
    #[must_use]
    pub fn keepalive(mut self, keepalive: Keepalive) -> Self {
        self.options.keepalive = Some(keepalive);
        self
    }

    /// Send no keepalives. A silent peer is then never detected, and while
    /// the receive buffer is full nothing keeps the connection alive. A
    /// close's reply bound is then
    /// [`CLOSE_REPLY_TIMEOUT`](crate::CLOSE_REPLY_TIMEOUT).
    #[must_use]
    pub fn no_keepalive(mut self) -> Self {
        self.options.keepalive = None;
        self
    }

    /// Set a single HTTP header on the WebSocket upgrade request. If a header with
    /// the same name was already set, its previous value is replaced.
    #[must_use]
    pub fn header<K: http::header::IntoHeaderName>(
        mut self,
        name: K,
        value: http::HeaderValue,
    ) -> Self {
        self.options.extra_headers.insert(name, value);
        self
    }

    /// Replace the entire set of extra HTTP headers.
    #[must_use]
    pub fn headers(mut self, headers: http::HeaderMap) -> Self {
        self.options.extra_headers = headers;
        self
    }

    /// Finish building, producing the configured [`ConnectOptions`].
    #[must_use]
    pub fn build(self) -> ConnectOptions {
        self.options
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_default_matches_default() {
        let built = ConnectOptions::builder().build();
        let default = ConnectOptions::default();
        assert_eq!(built.keepalive, default.keepalive);
        assert_eq!(built.extra_headers, default.extra_headers);
        assert_eq!(
            built.keepalive,
            Some(Keepalive::every(Duration::from_secs(2)))
        );
    }

    #[test]
    fn a_data_message_is_sent_as_the_keepalive_frame() {
        let message: KeepaliveMessage = DataMessage::text("tic").into();
        assert_eq!(message.to_message(), Message::text("tic"));
        let message = KeepaliveMessage::from(DataMessage::binary(vec![1u8]));
        assert_eq!(message.to_message(), Message::binary(vec![1u8]));
    }

    #[test]
    fn builder_sets_each_field() {
        let keepalive = Keepalive::every(Duration::from_secs(1))
            .message(KeepaliveMessage::from(DataMessage::text("ping")))
            .timeout(Duration::from_secs(10));
        let opts = ConnectOptions::builder()
            .keepalive(keepalive)
            .header("x-test", "v".parse().unwrap())
            .build();
        assert_eq!(opts.extra_headers.get("x-test").unwrap(), "v");
        let keepalive = opts.keepalive.unwrap();
        assert_eq!(keepalive.interval, Duration::from_secs(1));
        assert_eq!(
            keepalive.message,
            KeepaliveMessage::from(DataMessage::text("ping"))
        );
        assert_eq!(keepalive.timeout, Some(Duration::from_secs(10)));
        let opts = ConnectOptions::builder().no_keepalive().build();
        assert_eq!(opts.keepalive, None);
    }

    #[test]
    #[should_panic(expected = "keepalive interval must be non-zero")]
    fn zero_interval_is_rejected() {
        let _ = Keepalive::every(Duration::ZERO);
    }

    #[test]
    #[should_panic(expected = "keepalive timeout must be non-zero")]
    fn zero_timeout_is_rejected() {
        let _ = Keepalive::every(Duration::from_secs(1)).timeout(Duration::ZERO);
    }

    #[test]
    fn headers_replaces_whole_map() {
        let mut map = http::HeaderMap::new();
        map.insert("a", "1".parse().unwrap());
        map.insert("b", "2".parse().unwrap());
        let opts = ConnectOptions::builder()
            .header("z", "0".parse().unwrap())
            .headers(map)
            .build();
        assert_eq!(opts.extra_headers.len(), 2);
        assert_eq!(opts.extra_headers.get("a").unwrap(), "1");
        assert!(opts.extra_headers.get("z").is_none());
    }
}
