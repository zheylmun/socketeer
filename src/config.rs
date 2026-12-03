use bytes::Bytes;
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes, client::IntoClientRequest, http};
use url::Url;

use crate::Error;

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

/// When to probe an idle connection, and with what. Set with
/// [`ConnectOptionsBuilder::keepalive`].
///
/// Nothing is read from the peer while the receive buffer is full, with or
/// without keepalives, so a peer's Close is seen only once the consumer reads
/// again. Keepalives still go out meanwhile, so a peer that drops idle
/// connections keeps this one.
///
/// # Examples
///
/// ```
/// use socketeer::{ConnectOptions, Keepalive, KeepaliveMessage};
/// use std::time::Duration;
///
/// let options = ConnectOptions::builder()
///     .keepalive(
///         Keepalive::every(Duration::from_secs(10))
///             .message(KeepaliveMessage::Text("tic".into())),
///     )
///     .build();
/// # let _ = options;
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keepalive {
    pub(crate) interval: Duration,
    pub(crate) message: KeepaliveMessage,
}

impl Keepalive {
    /// The interval of [`Keepalive::default`], and so of
    /// [`ConnectOptions::default`].
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(2);

    /// Send a keepalive, a [`KeepaliveMessage::Ping`] unless [`Self::message`]
    /// replaces it, after `interval` with no traffic.
    ///
    /// # Arguments
    ///
    /// * `interval` - idle time before a keepalive is sent; not zero. One too
    ///   large for the clock to reach, such as [`Duration::MAX`], never falls
    ///   due, so no keepalive is sent.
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
        }
    }

    /// Send `message` as the keepalive instead of a [`KeepaliveMessage::Ping`],
    /// for APIs that expect their own heartbeat, such as Interactive Brokers'
    /// literal text `tic` or a binary heartbeat in a msgpack protocol.
    ///
    /// # Arguments
    ///
    /// * `message` - the frame sent as each keepalive.
    #[must_use]
    pub fn message(mut self, message: KeepaliveMessage) -> Self {
        self.message = message;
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
    /// A text frame.
    Text(Utf8Bytes),
    /// A binary frame.
    Binary(Bytes),
}

impl KeepaliveMessage {
    /// The frame to send.
    pub(crate) fn to_message(&self) -> Message {
        match self {
            Self::Ping => Message::Ping(Bytes::new()),
            Self::Text(text) => Message::Text(text.clone()),
            Self::Binary(payload) => Message::Binary(payload.clone()),
        }
    }
}

impl Default for Keepalive {
    /// A [`KeepaliveMessage::Ping`] after [`Keepalive::DEFAULT_INTERVAL`]
    /// without traffic.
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

    /// Send no keepalives. While the receive buffer is full nothing then
    /// keeps the connection alive.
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
    fn builder_sets_each_field() {
        let keepalive =
            Keepalive::every(Duration::from_secs(1)).message(KeepaliveMessage::Text("ping".into()));
        let opts = ConnectOptions::builder()
            .keepalive(keepalive)
            .header("x-test", "v".parse().unwrap())
            .build();
        assert_eq!(opts.extra_headers.get("x-test").unwrap(), "v");
        let keepalive = opts.keepalive.unwrap();
        assert_eq!(keepalive.interval, Duration::from_secs(1));
        assert_eq!(keepalive.message, KeepaliveMessage::Text("ping".into()));
        let opts = ConnectOptions::builder().no_keepalive().build();
        assert_eq!(opts.keepalive, None);
    }

    #[test]
    #[should_panic(expected = "keepalive interval must be non-zero")]
    fn zero_interval_is_rejected() {
        let _ = Keepalive::every(Duration::ZERO);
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
