use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

use crate::socket_loop::{
    EndBounds, Ending, Item, SocketSink, SocketStream, answer_close, close_message, encode_open,
    until,
};
use crate::{CloseReason, Codec, DataMessage, DecodeError, Error, RecvError, SendError};

/// Context available during the WebSocket handshake phase.
///
/// Provides methods to send and receive messages before the main socket loop starts.
/// Use this in [`ConnectionHandler::on_connected`] for authentication handshakes
/// and initial subscriptions.
///
/// The context is generic over the connection's [`Codec`], so the typed
/// [`Self::send`] and [`Self::recv`] methods speak the same encoding the rest of
/// the connection will use. [`Self::send_raw`] sends a frame as-is, for
/// protocols (e.g. IBKR's `api={session}` step) that don't fit the codec's
/// `Tx` shape.
///
/// The connection can end during the handshake: the peer's Close
/// ([`CloseReason::Peer`]), a Close sent from here, which waits within the
/// reply bound for the peer's answer ([`CloseReason::Local`], or
/// [`CloseReason::CloseUnanswered`] without one),
/// or a failed read or send ([`CloseReason::Socket`], or
/// [`CloseReason::KeepaliveTimeout`] when the kernel's bound under
/// [`Keepalive::timeout`](crate::Keepalive::timeout) failed it). The peer's
/// Close is answered within the same bound as once connected (see
/// [`CLOSE_REPLY_TIMEOUT`](crate::CLOSE_REPLY_TIMEOUT)). The context records the
/// first of these, every later call returns it, and connecting fails with it
/// even when [`ConnectionHandler::on_connected`] returns `Ok`.
pub struct HandshakeContext<'a, C: Codec> {
    sink: &'a mut SocketSink,
    stream: &'a mut SocketStream,
    codec: &'a C,
    /// The connection's reply bound, and what a socket time-out means.
    bounds: EndBounds,
    /// Why the connection ended during the handshake, once it has.
    ended: Option<CloseReason>,
}

impl<'a, C: Codec> HandshakeContext<'a, C> {
    pub(crate) fn new(
        sink: &'a mut SocketSink,
        stream: &'a mut SocketStream,
        codec: &'a C,
        bounds: EndBounds,
    ) -> Self {
        Self {
            sink,
            stream,
            codec,
            bounds,
            ended: None,
        }
    }

    /// The recorded end, once the connection has ended.
    pub(crate) fn check_ended(&self) -> Result<(), CloseReason> {
        self.ended.clone().map_or(Ok(()), Err)
    }

    /// Record why the connection ended, unless an end is already recorded,
    /// and return the recorded end.
    fn end(&mut self, reason: CloseReason) -> CloseReason {
        self.ended.get_or_insert(reason).clone()
    }

    /// Encode and send a value using the connection's [`Codec`].
    ///
    /// # Errors
    /// - [`SendError::Closed`] with the recorded [`CloseReason`] once the connection has
    ///   ended (see [`HandshakeContext`]), and on every call after that
    /// - [`SendError::Encode`] with the [`EncodeError`](crate::EncodeError) [`Codec::encode`] returns, if the value does not encode while the connection is open
    pub async fn send(&mut self, value: &C::Tx) -> Result<(), SendError> {
        let message = encode_open(self.check_ended(), self.codec, value)?;
        Ok(self.send_frame(message.into()).await?)
    }

    /// Send one frame, or return the recorded end once there is one. A Close
    /// that goes out ends the connection as this side's, once the peer
    /// answers it or the reply bound passes. A Close, raw frame or not, goes
    /// out as the loop sends it: after any Pong owed, and as a Close
    /// tungstenite knows of, so nothing follows it.
    async fn send_frame(&mut self, message: Message) -> Result<(), CloseReason> {
        self.check_ended()?;
        let close = crate::socket_loop::is_close(&message);
        let sent = if close {
            match self.sink.flush().await {
                Ok(()) => self.sink.send(close_message(message)).await,
                failed => failed,
            }
        } else {
            self.sink.send(message).await
        };
        if let Err(error) = sent {
            return Err(self.end(self.bounds.socket_failed(error)));
        }
        if close {
            self.await_answer().await;
        }
        Ok(())
    }

    /// Wait for the peer to answer this side's Close, within the reply bound,
    /// discarding data frames meanwhile. Unanswered is recorded first, so a
    /// caller that stops waiting still finds the end.
    async fn await_answer(&mut self) {
        self.end(CloseReason::CloseUnanswered { sent: true });
        let stream = &mut *self.stream;
        let answered = until(self.bounds.reply_by(), async {
            loop {
                match Item::of(stream.next().await) {
                    Item::Data(_) | Item::Control => {}
                    Item::End(Ending::Close(reply)) => return Some(reply),
                    Item::End(_) => return None,
                }
            }
        })
        .await;
        if let Ok(Some(reply)) = answered {
            self.ended = Some(CloseReason::Local { reply });
        }
    }

    /// Receive and decode the next message using the connection's [`Codec`].
    ///
    /// The peer's Close is returned as
    /// [`RecvError::Closed`] with [`CloseReason::Peer`], carrying its frame,
    /// whatever the codec.
    /// # Errors
    /// - [`RecvError::Closed`] with the recorded [`CloseReason`] once the connection has
    ///   ended (see [`HandshakeContext`]), and on every call after that
    /// - [`RecvError::Decode`] with the [`DecodeError`](crate::DecodeError) [`Codec::decode`] returns, if the message does not decode
    pub async fn recv(&mut self) -> Result<C::Rx, RecvError> {
        let frame = self.recv_raw().await?;
        Ok(self.codec.decode(frame)?)
    }

    /// Send a raw [`Message`] during the handshake, without running the codec:
    /// a data frame the codec's `Tx` does not fit (e.g. IBKR's literal
    /// `api={session_id}` auth string, sent as [`Message::text`]), a control
    /// frame such as a Ping, or a [`Message::Close`], which waits for
    /// the peer's answer within the reply bound and returns `Ok` either way;
    /// how the connection ended is then recorded (see [`HandshakeContext`]),
    /// and connecting fails with it.
    /// # Errors
    /// - The recorded [`CloseReason`] once the connection has ended (see
    ///   [`HandshakeContext`]), and on every call after that
    pub async fn send_raw(&mut self, message: Message) -> Result<(), CloseReason> {
        self.send_frame(message).await
    }

    /// Receive the next text message during the handshake.
    ///
    /// Returns an error if a Binary message is received, or if the connection
    /// closes.
    /// # Errors
    /// - [`RecvError::Closed`] with the recorded [`CloseReason`] once the connection has
    ///   ended (see [`HandshakeContext`]), and on every call after that
    /// - [`RecvError::Decode`] with [`DecodeError::UnexpectedMessage`], handing it back, if a Binary message is received
    pub async fn recv_text(&mut self) -> Result<String, RecvError> {
        match self.recv_raw().await? {
            DataMessage::Text(text) => Ok(text.to_string()),
            binary @ DataMessage::Binary(_) => Err(DecodeError::UnexpectedMessage(binary).into()),
        }
    }

    /// Receive the next data frame during the handshake without decoding.
    ///
    /// Returns the next [`DataMessage`] as-is. The peer's [`Message::Close`]
    /// ends the connection, and is returned as [`CloseReason::Peer`] with its
    /// frame.
    /// # Errors
    /// - The recorded [`CloseReason`] once the connection has ended (see
    ///   [`HandshakeContext`]), and on every call after that
    pub async fn recv_raw(&mut self) -> Result<DataMessage, CloseReason> {
        loop {
            self.check_ended()?;
            match Item::of(self.stream.next().await) {
                Item::Data(message) => return Ok(message),
                Item::Control => {}
                Item::End(ending) => {
                    let answer = ending.is_close();
                    // Recorded before the reply, so a caller that stops
                    // waiting on the reply still finds the end.
                    let reason = self.end(ending.reason(self.bounds));
                    // Answer it, as the socket loop does, so the peer sees a
                    // closing handshake rather than a dropped connection,
                    // within the bound, so a peer that stops reading cannot
                    // hold the handshake.
                    if answer {
                        answer_close(self.sink, self.bounds.reply_by()).await;
                    }
                    return Err(reason);
                }
            }
        }
    }
}

/// Trait for handling WebSocket connection lifecycle events.
///
/// Implement this trait to run custom logic during connection setup (e.g., authentication
/// handshakes, subscriptions) and when reconnecting. [`Self::on_connected`] runs on
/// the initial connection and on every reconnect; [`Self::on_reconnecting`] runs
/// first, once [`Socketeer::reconnect`](crate::Socketeer::reconnect) has closed the
/// old connection.
///
/// The trait is generic over the connection's [`Codec`] so that
/// [`Self::on_connected`] sees a [`HandshakeContext`] specialized to that codec.
/// A handler that doesn't care about the codec can implement
/// `ConnectionHandler<C>` for all `C: Codec` (see [`NoopHandler`]).
///
/// # Example
///
/// ```rust,no_run
/// use socketeer::{Codec, ConnectionHandler, HandshakeContext, Error, Message};
///
/// struct AlpacaAuth {
///     api_key: String,
///     api_secret: String,
/// }
///
/// impl<C: Codec> ConnectionHandler<C> for AlpacaAuth {
///     async fn on_connected(&mut self, ctx: &mut HandshakeContext<'_, C>) -> Result<(), Error> {
///         // Wait for the welcome frame
///         let _ = ctx.recv_raw().await?;
///         // Send auth as plain text — works regardless of the negotiated codec
///         ctx.send_raw(Message::text(format!(
///             r#"{{"action":"auth","key":"{}","secret":"{}"}}"#,
///             self.api_key, self.api_secret
///         ))).await?;
///         let _ = ctx.recv_raw().await?;
///         Ok(())
///     }
/// }
/// ```
pub trait ConnectionHandler<C: Codec>: Send + 'static {
    /// Called after the WebSocket upgrade completes, before the socket loop starts.
    ///
    /// Use this for authentication handshakes, initial subscriptions, or any
    /// setup that must happen before normal message processing begins.
    /// This is also called after a reconnect.
    ///
    /// If the connection ends during the handshake (see [`HandshakeContext`]),
    /// connecting fails with that end as [`Error::Closed`], even when this
    /// method returns `Ok`. An `Err` returned here is what connecting fails with.
    fn on_connected(
        &mut self,
        ctx: &mut HandshakeContext<'_, C>,
    ) -> impl std::future::Future<Output = Result<(), Error>> + Send {
        let _ = ctx;
        async { Ok(()) }
    }

    /// Called by [`Socketeer::reconnect`](crate::Socketeer::reconnect) once
    /// the old connection has ended, before connecting again. A connection
    /// that ends without a `reconnect` does not call it.
    ///
    /// # Arguments
    ///
    /// * `reason` - How the old connection ended; any [`CloseReason`]. On a
    ///   connection still open when `reconnect` was called, it is how the
    ///   Close `reconnect` sent ended, as for
    ///   [`Socketeer::close`](crate::Socketeer::close) (the reason
    ///   [`Socketeer::close_reason`](crate::Socketeer::close_reason) would
    ///   then hold): for example [`CloseReason::Local`] when the peer
    ///   answered, or [`CloseReason::CloseUnanswered`] when it did not. On
    ///   one already ended, it is the reason it ended with.
    fn on_reconnecting(
        &mut self,
        reason: CloseReason,
    ) -> impl std::future::Future<Output = ()> + Send {
        let _ = reason;
        async {}
    }
}

/// Default no-op connection handler.
///
/// Used when no lifecycle hooks are needed (the simple case). Implements
/// [`ConnectionHandler<C>`] for every codec.
#[derive(Debug, Clone, Copy)]
pub struct NoopHandler;

impl<C: Codec> ConnectionHandler<C> for NoopHandler {}
