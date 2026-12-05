use std::fmt;
use std::sync::Arc;

use thiserror::Error;
use tokio_tungstenite::tungstenite::{self, Message, protocol::CloseFrame};

/// Error type for the Socketeer library.
/// This type is used to represent all possible external errors that can occur when using the Socketeer library.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// Url Parse Error
    #[error("Failed to parse URL {url:?}")]
    UrlParse {
        /// The URL that failed to parse
        url: String,
        /// The source of the error, from the [URL crate](https://docs.rs/url/2.2.2/url/enum.ParseError.html)
        #[source]
        source: url::ParseError,
    },
    /// Connecting failed: the request could not be built or sent, or the
    /// WebSocket upgrade was refused. Once connected, a failing socket ends
    /// the connection as [`Error::Closed`] with
    /// [`CloseReason::Socket`].
    #[error("WebSocket connect failed")]
    Connect(#[source] tungstenite::Error),
    /// The connection has ended, or, for a send, this side has begun closing
    /// it (see [`CloseReason::Closing`]).
    #[error("WebSocket closed")]
    Closed {
        /// Why the connection ended.
        #[from]
        reason: CloseReason,
    },
    /// Error thrown if a message type not handled by `socketeer` is received.
    #[error("Unexpected Message type: {0}")]
    UnexpectedMessageType(Box<Message>),
    /// Error thrown if a [`crate::Codec`] fails to encode or decode a message.
    #[error("Codec error")]
    Codec(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Why a connection ended.
///
/// Once a connection ends, every handle reports the same reason (a send
/// refused before then reports [`CloseReason::Closing`]; see it):
/// - each method returns it: bare from a method whose only failure is the
///   end, and as [`Error::Closed`] from one that also runs the codec.
///   Receiving first delivers the frames that arrived before the end;
/// - the close methods succeed when it [`is_graceful`](Self::is_graceful);
/// - a [`Stream`](futures::Stream) of messages yields those earlier frames,
///   then ends at once on a graceful end, or after one
///   [`Error::Closed`] otherwise;
/// - [`Socketeer::close_reason`](crate::Socketeer::close_reason),
///   [`SocketeerTx::close_reason`](crate::SocketeerTx::close_reason) and
///   [`SocketeerRx::close_reason`](crate::SocketeerRx::close_reason) give it
///   either way.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CloseReason {
    /// This side closed it and the peer answered: a Close from this side
    /// went out, by any path (such as
    /// [`Socketeer::close`](crate::Socketeer::close) or
    /// [`SocketeerTx::close`](crate::SocketeerTx::close)), and the peer's
    /// Close came back, completing the closing handshake.
    #[non_exhaustive]
    Local {
        /// The [`CloseFrame`] the peer answered with, if any. A peer that
        /// rejected this side's Close says so here, such as with
        /// [`CloseCode::Protocol`](tungstenite::protocol::frame::coding::CloseCode::Protocol)
        /// for a code this side may not send.
        reply: Option<CloseFrame>,
    },
    /// This side's close has begun and its end is not yet known: what a send
    /// is refused with, at once, from the moment any handle's close begins,
    /// or a [`Message::Close`] is sent raw, until the connection ends. It is
    /// never a connection's end, so none of
    /// [`Socketeer::close_reason`](crate::Socketeer::close_reason),
    /// [`SocketeerTx::close_reason`](crate::SocketeerTx::close_reason) and
    /// [`SocketeerRx::close_reason`](crate::SocketeerRx::close_reason) returns
    /// it, and it is not graceful, since the close may still end
    /// [`CloseReason::CloseUnanswered`].
    Closing,
    /// A close this side began ended without the peer's answer: the reply
    /// bound (see [`CLOSE_REPLY_TIMEOUT`](crate::CLOSE_REPLY_TIMEOUT))
    /// passed, or every handle went, first, or, once this side's Close went
    /// out, the socket ended or failed or the runtime running the connection
    /// shut down. A socket that fails before the Close goes out ends the
    /// connection with its own reason, such as [`CloseReason::Socket`].
    #[non_exhaustive]
    CloseUnanswered {
        /// Whether this side's Close went out before the end.
        sent: bool,
    },
    /// The peer closed it before this side's Close went out.
    #[non_exhaustive]
    Peer {
        /// The [`CloseFrame`] the peer sent, if any. A code a peer may not
        /// send (such as
        /// [`CloseCode::Status`](tungstenite::protocol::frame::coding::CloseCode::Status)
        /// or
        /// [`CloseCode::Abnormal`](tungstenite::protocol::frame::coding::CloseCode::Abnormal))
        /// arrives as
        /// [`CloseCode::Protocol`](tungstenite::protocol::frame::coding::CloseCode::Protocol)
        /// instead, with tungstenite's reason text in place of the peer's.
        frame: Option<CloseFrame>,
    },
    /// The peer stayed silent past the keepalive deadline after connecting
    /// returned, so it was presumed dead and ended, or, on Linux, left a
    /// write unacknowledged that long, from the connection's handshake on.
    /// When that deadline falls, and what of connecting it covers, is set
    /// out under
    /// [`Keepalive::timeout`](crate::Keepalive::timeout).
    KeepaliveTimeout,
    /// The socket failed.
    Socket(Arc<tungstenite::Error>),
    /// The handles that send, or the one that receives, were dropped without
    /// closing the connection, or the runtime running it shut down before
    /// this side's Close went out (after it, see
    /// [`CloseReason::CloseUnanswered`]). Dropping a handle sends no Close;
    /// call [`Socketeer::close`](crate::Socketeer::close) or
    /// [`SocketeerTx::close`](crate::SocketeerTx::close) first to close it.
    Dropped,
}

impl CloseReason {
    /// Whether the connection was closed by either side, rather than failing
    /// or being abandoned: [`CloseReason::Local`] or [`CloseReason::Peer`].
    /// A close the peer left unanswered ([`CloseReason::CloseUnanswered`])
    /// is not.
    #[must_use]
    pub fn is_graceful(&self) -> bool {
        matches!(self, Self::Local { .. } | Self::Peer { .. })
    }
}

impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { .. } => f.write_str("closed by this side"),
            Self::Closing => f.write_str("this side is closing"),
            Self::CloseUnanswered { sent: true } => {
                f.write_str("closed by this side, unanswered by the peer")
            }
            Self::CloseUnanswered { sent: false } => {
                f.write_str("closed by this side before its Close could go out")
            }
            Self::Peer { frame: Some(frame) } => write!(f, "closed by the peer ({frame})"),
            Self::Peer { frame: None } => f.write_str("closed by the peer"),
            Self::KeepaliveTimeout => f.write_str("peer silent past the keepalive deadline"),
            Self::Socket(_) => f.write_str("socket failed"),
            Self::Dropped => f.write_str("abandoned without closing"),
        }
    }
}

/// The socket failure behind [`CloseReason::Socket`] is its source.
impl std::error::Error for CloseReason {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Socket(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}
