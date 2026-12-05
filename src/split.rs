//! Owned, splittable handles for concurrent send/receive use.
//!
//! [`Socketeer::split`](crate::Socketeer::split) divides a connected client
//! into a cloneable [`SocketeerTx`] send half and a [`SocketeerRx`] receive
//! half that can move into separate tasks. [`SocketeerRx::reunite`] recombines
//! them to regain the full [`Socketeer`](crate::Socketeer) handle.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::Stream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Message, protocol::CloseFrame};
use url::Url;

use crate::socket_loop::{
    EndSlot, Inbound, TxChannelPayload, encode_open, normal_close, poll_recv_raw, recv_raw,
    send_close, send_confirmed, send_unconfirmed,
};
use crate::{
    CloseReason, Codec, ConnectOptions, ConnectionHandler, DataMessage, NoopHandler, RecvError,
    SendError, SendRawError, Socketeer,
};

/// The cloneable send half of a [`Socketeer`](crate::Socketeer), produced by
/// [`Socketeer::split`](crate::Socketeer::split). Clone it to send from
/// multiple tasks concurrently.
pub struct SocketeerTx<C: Codec> {
    pub(crate) sender: mpsc::Sender<TxChannelPayload>,
    pub(crate) codec: C,
    pub(crate) end_slot: Arc<EndSlot>,
}

impl<C: Codec + Clone> Clone for SocketeerTx<C> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            codec: self.codec.clone(),
            end_slot: Arc::clone(&self.end_slot),
        }
    }
}

impl<C: Codec> std::fmt::Debug for SocketeerTx<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocketeerTx").finish_non_exhaustive()
    }
}

impl<C: Codec> SocketeerTx<C> {
    /// Encode and send a message, awaiting confirmation that this specific send
    /// reached the socket. See [`Socketeer::send`](crate::Socketeer::send).
    /// # Errors
    /// - [`SendError::Encode`] with the [`EncodeError`](crate::EncodeError) [`Codec::encode`] returns, if the value does not encode while the connection is open
    /// - [`SendError::Closed`] once the connection has ended, with its [`CloseReason`]
    /// - [`SendError::Closing`] at once, once this side began closing
    pub async fn send(&self, message: C::Tx) -> Result<(), SendError> {
        let encoded = encode_open(self.end_slot.ensure_open(), &self.codec, &message)?;
        Ok(self.send_raw(encoded.into()).await?)
    }

    /// Send a raw [`Message`], awaiting confirmation, as
    /// [`Socketeer::send_raw`] does, a [`Message::Close`] included.
    /// # Errors
    /// - [`SendRawError::Closed`] once the connection has ended, with its
    ///   [`CloseReason`]
    /// - [`SendRawError::Closing`] at once, once this side began closing
    pub async fn send_raw(&self, message: Message) -> Result<(), SendRawError> {
        send_confirmed(&self.sender, &self.end_slot, message).await
    }

    /// Encode and send a message fire-and-forget: applies backpressure but does
    /// not await the loop's per-send result, skipping the round-trip. Returns
    /// `Ok(())` once enqueued; a later socket-send failure ends the
    /// connection, and surfaces through the receive half and
    /// [`Self::close_reason`].
    /// # Errors
    /// - [`SendError::Encode`] with the [`EncodeError`](crate::EncodeError) [`Codec::encode`] returns, if the value does not encode while the connection is open
    /// - [`SendError::Closed`] once the connection has ended, with its [`CloseReason`]
    /// - [`SendError::Closing`] at once, once this side began closing
    pub async fn send_unconfirmed(&self, message: C::Tx) -> Result<(), SendError> {
        let encoded = encode_open(self.end_slot.ensure_open(), &self.codec, &message)?;
        Ok(self.send_raw_unconfirmed(encoded.into()).await?)
    }

    /// Send a raw [`Message`] fire-and-forget. See [`Self::send_unconfirmed`].
    /// A [`Message::Close`] begins this side's close and returns once
    /// queued; [`Self::close`] waits for the connection's end and reports it.
    /// # Errors
    /// - [`SendRawError::Closed`] once the connection has ended, with its
    ///   [`CloseReason`]
    /// - [`SendRawError::Closing`] at once, once this side began closing
    pub async fn send_raw_unconfirmed(&self, message: Message) -> Result<(), SendRawError> {
        send_unconfirmed(&self.sender, &self.end_slot, message).await
    }

    /// Why the connection ended, or [`None`] while it is still open.
    #[must_use]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.end_slot.reason()
    }

    /// Close the connection and wait for it to end: it succeeds when the
    /// peer answers, or closed first. The Close carries
    /// [`CloseCode::Normal`](tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal);
    /// [`Self::close_with`] sends one of your own, and is otherwise this.
    /// The receive half observes its stream
    /// ending as the signal that the connection has closed, after the frames
    /// the peer sent before its reply.
    ///
    /// Returns once the connection has ended, whichever handle began the
    /// close. It succeeds when the connection ended gracefully, by either
    /// side ([`CloseReason::is_graceful`]).
    ///
    /// The close waits for the peer's reply within the reply bound, as
    /// [`Socketeer::close`](crate::Socketeer::close) sets out. While the
    /// receive half's buffer is full, the peer's reply waits unread behind
    /// it, and the bound ends the close unanswered.
    /// # Errors
    /// - The connection's [`CloseReason`] if it ended other than gracefully,
    ///   such as [`CloseReason::CloseUnanswered`]
    pub async fn close(&self) -> Result<(), CloseReason> {
        self.close_with(normal_close()).await
    }

    /// Close the connection as [`Self::close`] does, with `frame` as this
    /// side's Close: a close code and reason of your own. A close already
    /// under way is joined, and `frame` is not sent.
    ///
    /// # Arguments
    ///
    /// * `frame` - the Close to send. RFC 6455 limits its reason to 123
    ///   bytes and its code to those
    ///   [`CloseCode::is_allowed`](tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::is_allowed)
    ///   accepts; a frame breaking either rule is sent as is, and the peer
    ///   may reject it in its answer (see
    ///   [`CloseReason::Local`])
    ///
    /// # Errors
    /// - As [`Self::close`]
    pub async fn close_with(&self, frame: CloseFrame) -> Result<(), CloseReason> {
        send_close(&self.sender, &self.end_slot, frame).await
    }
}

/// The receive half of a [`Socketeer`](crate::Socketeer), produced by
/// [`Socketeer::split`](crate::Socketeer::split). Implements
/// [`Stream`](futures::Stream) and can be recombined with a [`SocketeerTx`] via
/// [`reunite`](Self::reunite).
pub struct SocketeerRx<C: Codec, Handler = NoopHandler, const CHANNEL_SIZE: usize = 256>
where
    Handler: ConnectionHandler<C>,
{
    pub(crate) receiver: Inbound,
    pub(crate) codec: C,
    pub(crate) end_slot: Arc<EndSlot>,
    pub(crate) socket_handle: JoinHandle<()>,
    pub(crate) url: Url,
    pub(crate) options: ConnectOptions,
    pub(crate) handler: Handler,
}

impl<C: Codec, Handler, const CHANNEL_SIZE: usize> std::fmt::Debug
    for SocketeerRx<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocketeerRx")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl<C: Codec, Handler, const CHANNEL_SIZE: usize> SocketeerRx<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C>,
{
    /// Why the connection ended, or [`None`] while it is still open.
    ///
    /// A [`Stream`](futures::Stream) consumer can call this after the stream
    /// ends to learn the [`CloseReason`].
    #[must_use]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.end_slot.reason()
    }

    /// Wait for the next decoded message. See
    /// [`Socketeer::next_message`](crate::Socketeer::next_message).
    /// # Errors
    /// - [`RecvError::Closed`] once the connection has ended and the frames received
    ///   before the end have been delivered, with its [`CloseReason`]
    /// - [`RecvError::Decode`] with the [`DecodeError`](crate::DecodeError) [`Codec::decode`] returns, if the message does not decode
    pub async fn next_message(&mut self) -> Result<C::Rx, RecvError> {
        let message = recv_raw(&mut self.receiver, &self.end_slot).await?;
        Ok(self.codec.decode(message)?)
    }

    /// Wait for the next [`DataMessage`] without decoding.
    /// # Errors
    /// - The connection's [`CloseReason`] once it has ended and the frames received
    ///   before the end have been delivered
    pub async fn next_raw_message(&mut self) -> Result<DataMessage, CloseReason> {
        recv_raw(&mut self.receiver, &self.end_slot).await
    }

    /// Recombine with a [`SocketeerTx`] to restore the full
    /// [`Socketeer`](crate::Socketeer) handle (and thus `close` /
    /// `reconnect`).
    ///
    /// # Errors
    /// Returns [`ReuniteError`] (carrying both halves back) if `tx` did not come
    /// from the same [`split`](crate::Socketeer::split) as `self`.
    // ReuniteError intentionally carries both halves back to the caller; boxing
    // it would change the public API and force callers to dereference to destructure.
    #[allow(clippy::result_large_err)]
    pub fn reunite(
        self,
        tx: SocketeerTx<C>,
    ) -> Result<Socketeer<C, Handler, CHANNEL_SIZE>, ReuniteError<C, Handler, CHANNEL_SIZE>> {
        if Arc::ptr_eq(&self.end_slot, &tx.end_slot) {
            Ok(Socketeer::from_parts(
                self.url,
                self.options,
                self.codec,
                self.handler,
                self.receiver,
                tx.sender,
                self.socket_handle,
                self.end_slot,
            ))
        } else {
            Err(ReuniteError { tx, rx: self })
        }
    }
}

/// Error returned by [`SocketeerRx::reunite`] when the two halves did not come
/// from the same [`Socketeer::split`](crate::Socketeer::split). Carries both
/// halves back so the caller can recover them.
pub struct ReuniteError<C: Codec, Handler = NoopHandler, const CHANNEL_SIZE: usize = 256>
where
    Handler: ConnectionHandler<C>,
{
    /// The send half passed to `reunite`.
    pub tx: SocketeerTx<C>,
    /// The receive half `reunite` was called on.
    pub rx: SocketeerRx<C, Handler, CHANNEL_SIZE>,
}

impl<C: Codec, Handler, const CHANNEL_SIZE: usize> std::fmt::Debug
    for ReuniteError<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReuniteError").finish_non_exhaustive()
    }
}

impl<C: Codec, Handler, const CHANNEL_SIZE: usize> std::fmt::Display
    for ReuniteError<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tried to reunite a SocketeerTx and SocketeerRx from different connections")
    }
}

impl<C: Codec, Handler, const CHANNEL_SIZE: usize> std::error::Error
    for ReuniteError<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C>,
{
}

/// Yields each inbound message, decoded, and ends when the connection does,
/// as [`CloseReason`] sets out. The reason is then available from
/// [`SocketeerRx::close_reason`]. A message that does not decode is yielded as
/// [`RecvError::Decode`], and the stream goes on.
impl<C: Codec + Unpin, Handler, const CHANNEL_SIZE: usize> Stream
    for SocketeerRx<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C> + Unpin,
{
    type Item = Result<C::Rx, RecvError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        poll_recv_raw(&mut this.receiver, &this.end_slot, cx).map(|frame| {
            frame.map(|result| result.and_then(|message| Ok(this.codec.decode(message)?)))
        })
    }
}
