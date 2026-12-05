use std::fmt;
use std::sync::Arc;

use thiserror::Error;

use crate::{DecodeError, EncodeError};
use tokio_tungstenite::tungstenite::{self, protocol::CloseFrame};

/// The error of connecting, reconnecting and the
/// [`ConnectionHandler`](crate::ConnectionHandler)'s handshake. Typed sends
/// and receives return [`SendError`] and [`RecvError`], and raw sends
/// [`SendRawError`], which convert into it.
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
    /// the connection with [`CloseReason::Socket`].
    #[error("WebSocket connect failed")]
    Connect(#[source] tungstenite::Error),
    /// The connection ended while connecting or during the
    /// [`ConnectionHandler`](crate::ConnectionHandler)'s handshake, or a
    /// [`CloseReason`], [`SendError::Closed`], [`SendRawError::Closed`] or
    /// [`RecvError::Closed`] was converted into an [`Error`](enum@Error) (as
    /// `?` does).
    #[error("WebSocket closed")]
    Closed {
        /// Why the connection ended.
        #[from]
        reason: CloseReason,
    },
    /// A send's [`SendError::Closing`] or [`SendRawError::Closing`] was
    /// converted into an [`Error`](enum@Error) (as `?` does): this side had
    /// begun closing, and the connection had not ended.
    #[error("WebSocket closing")]
    Closing,
    /// The connection's [`Codec`](crate::Codec) could not encode a value.
    #[error(transparent)]
    Encode(#[from] EncodeError),
    /// A received message could not be decoded.
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

/// Why a typed send failed: what [`Socketeer::send`](crate::Socketeer::send),
/// [`SocketeerTx::send`](crate::SocketeerTx::send),
/// [`SocketeerTx::send_unconfirmed`](crate::SocketeerTx::send_unconfirmed)
/// and [`HandshakeContext::send`](crate::HandshakeContext::send) return.
/// Converts into [`Error`](enum@Error), so `?` into it works.
#[derive(Debug, Error)]
pub enum SendError {
    /// The connection has ended.
    #[error("WebSocket closed")]
    Closed {
        /// Why the connection ended.
        #[from]
        reason: CloseReason,
    },
    /// This side has begun closing the connection and it has not ended yet,
    /// so the send was refused at once; see [`SendRawError::Closing`].
    #[error("WebSocket closing")]
    Closing,
    /// The connection's [`Codec`](crate::Codec) could not encode the value.
    #[error(transparent)]
    Encode(#[from] EncodeError),
}

/// Why a raw send failed: what
/// [`Socketeer::send_raw`](crate::Socketeer::send_raw),
/// [`SocketeerTx::send_raw`](crate::SocketeerTx::send_raw) and
/// [`SocketeerTx::send_raw_unconfirmed`](crate::SocketeerTx::send_raw_unconfirmed)
/// return. Converts into [`SendError`] and [`Error`](enum@Error), so `?` into
/// either works.
#[derive(Debug, Clone, Error)]
pub enum SendRawError {
    /// The connection has ended.
    #[error("WebSocket closed")]
    Closed {
        /// Why the connection ended.
        #[from]
        reason: CloseReason,
    },
    /// This side has begun closing the connection and it has not ended yet:
    /// from the moment any handle's close begins, or a
    /// [`Message::Close`](tungstenite::Message::Close) is sent raw, every
    /// send is refused at once with this until the connection ends. The
    /// close's end is not known yet; [`Socketeer::close`](crate::Socketeer::close)
    /// and [`SocketeerTx::close`](crate::SocketeerTx::close) wait for it.
    #[error("WebSocket closing")]
    Closing,
}

/// Why a typed receive failed: what
/// [`Socketeer::next_message`](crate::Socketeer::next_message),
/// [`SocketeerRx::next_message`](crate::SocketeerRx::next_message),
/// [`HandshakeContext::recv`](crate::HandshakeContext::recv) and
/// [`HandshakeContext::recv_text`](crate::HandshakeContext::recv_text) return,
/// and the error a [`Stream`](futures::Stream) of messages yields. Converts
/// into [`Error`](enum@Error), so `?` into it works.
#[derive(Debug, Error)]
pub enum RecvError {
    /// The connection has ended.
    #[error("WebSocket closed")]
    Closed {
        /// Why the connection ended.
        #[from]
        reason: CloseReason,
    },
    /// A received message could not be decoded.
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

impl Error {
    /// Why the connection ended, for [`Error::Closed`]; `None` for every
    /// other variant, [`Error::Closing`] included.
    #[must_use]
    pub fn close_reason(&self) -> Option<&CloseReason> {
        match self {
            Self::Closed { reason } => Some(reason),
            _ => None,
        }
    }
}

impl SendError {
    /// Why the connection ended, for [`SendError::Closed`]; `None` for every
    /// other variant, [`SendError::Closing`] included.
    #[must_use]
    pub fn close_reason(&self) -> Option<&CloseReason> {
        match self {
            Self::Closed { reason } => Some(reason),
            Self::Closing | Self::Encode(_) => None,
        }
    }
}

impl SendRawError {
    /// Why the connection ended, for [`SendRawError::Closed`]; `None` for
    /// [`SendRawError::Closing`].
    #[must_use]
    pub fn close_reason(&self) -> Option<&CloseReason> {
        match self {
            Self::Closed { reason } => Some(reason),
            Self::Closing => None,
        }
    }
}

impl From<SendRawError> for SendError {
    fn from(error: SendRawError) -> Self {
        match error {
            SendRawError::Closed { reason } => Self::Closed { reason },
            SendRawError::Closing => Self::Closing,
        }
    }
}

impl From<SendRawError> for Error {
    fn from(error: SendRawError) -> Self {
        SendError::from(error).into()
    }
}

impl RecvError {
    /// Why the connection ended, for [`RecvError::Closed`]; `None` for every
    /// other variant.
    #[must_use]
    pub fn close_reason(&self) -> Option<&CloseReason> {
        match self {
            Self::Closed { reason } => Some(reason),
            Self::Decode(_) => None,
        }
    }
}

impl From<SendError> for Error {
    fn from(error: SendError) -> Self {
        match error {
            SendError::Closed { reason } => Self::Closed { reason },
            SendError::Closing => Self::Closing,
            SendError::Encode(error) => Self::Encode(error),
        }
    }
}

impl From<RecvError> for Error {
    fn from(error: RecvError) -> Self {
        match error {
            RecvError::Closed { reason } => Self::Closed { reason },
            RecvError::Decode(error) => Self::Decode(error),
        }
    }
}

/// Why a connection ended.
///
/// Once a connection ends, every handle reports the same reason (a send
/// refused before then, once this side began closing, reports
/// [`SendRawError::Closing`] or [`SendError::Closing`] instead):
/// - each method returns it: bare from a method whose only failure is the
///   end, as [`SendRawError::Closed`] from a raw send, and as
///   [`SendError::Closed`] or [`RecvError::Closed`] from one that also runs
///   the codec.
///   Receiving first delivers the frames that arrived before the end;
/// - the close methods succeed when it [`is_graceful`](Self::is_graceful);
/// - a [`Stream`](futures::Stream) of messages yields those earlier frames,
///   then ends at once on a graceful end, or after one
///   [`RecvError::Closed`] otherwise;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_reason_is_the_reason_of_a_closed_error_only() {
        let send = SendError::Closed {
            reason: CloseReason::Dropped,
        };
        assert!(matches!(send.close_reason(), Some(CloseReason::Dropped)));
        assert!(SendError::Closing.close_reason().is_none());
        assert!(SendRawError::Closing.close_reason().is_none());
        assert!(Error::from(SendRawError::Closing).close_reason().is_none());
        let encode = SendError::Encode(EncodeError::Custom("no".into()));
        assert!(encode.close_reason().is_none());

        let recv = RecvError::Closed {
            reason: CloseReason::Dropped,
        };
        assert!(matches!(recv.close_reason(), Some(CloseReason::Dropped)));
        let decode = RecvError::Decode(DecodeError::Custom("no".into()));
        assert!(decode.close_reason().is_none());

        let error = Error::from(recv);
        assert!(matches!(error.close_reason(), Some(CloseReason::Dropped)));
        assert!(Error::from(decode).close_reason().is_none());
    }

    #[test]
    fn a_send_error_converts_to_the_matching_error() {
        let closed = Error::from(SendError::Closed {
            reason: CloseReason::Dropped,
        });
        assert!(matches!(
            closed,
            Error::Closed {
                reason: CloseReason::Dropped
            }
        ));
        let encode = Error::from(SendError::Encode(EncodeError::Custom("x".into())));
        assert!(matches!(encode, Error::Encode(EncodeError::Custom(_))));
    }

    #[test]
    fn a_recv_error_converts_to_the_matching_error() {
        let closed = Error::from(RecvError::Closed {
            reason: CloseReason::Dropped,
        });
        assert!(matches!(
            closed,
            Error::Closed {
                reason: CloseReason::Dropped
            }
        ));
        let decode = Error::from(RecvError::Decode(DecodeError::Custom("x".into())));
        assert!(matches!(decode, Error::Decode(DecodeError::Custom(_))));
    }
}
