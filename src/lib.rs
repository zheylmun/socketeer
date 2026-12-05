#![doc = include_str!("../README.md")]
// The README names `MsgPackCodec`, which exists only with `msgpack`; link it
// to this version's docs.rs page without the feature.
#![doc = ""]
#![cfg_attr(feature = "msgpack", doc = "[`MsgPackCodec`]: crate::MsgPackCodec")]
#![cfg_attr(
    not(feature = "msgpack"),
    doc = concat!(
        "[`MsgPackCodec`]: https://docs.rs/socketeer/",
        env!("CARGO_PKG_VERSION"),
        "/socketeer/struct.MsgPackCodec.html"
    )
)]
#![deny(missing_docs)]
mod codec;
mod config;
mod error;
mod handler;
#[cfg(feature = "mocking")]
mod mock_server;
mod socket_loop;
mod split;
mod stamped;

pub use bytes::Bytes;
#[cfg(feature = "msgpack")]
pub use codec::MsgPackCodec;
pub use codec::{Codec, DataMessage, DecodeError, EncodeError, JsonCodec, RawCodec};
pub use config::{ConnectOptions, ConnectOptionsBuilder, Keepalive, KeepaliveMessage};
pub use error::{CloseReason, Error, RecvError, SendError, SendRawError};
pub use handler::{ConnectionHandler, HandshakeContext, NoopHandler};
#[cfg(all(feature = "mocking", feature = "msgpack"))]
pub use mock_server::msgpack_echo_server;
#[cfg(feature = "mocking")]
pub use mock_server::{
    EchoControlMessage, WebSocketStreamType, auth_echo_server, echo_server, get_mock_address,
};
/// The `rmp-serde` whose errors [`EncodeError::MsgPack`] and
/// [`DecodeError::MsgPack`] carry.
#[cfg(feature = "msgpack")]
pub use rmp_serde;
/// The `serde_json` whose error [`EncodeError::Json`] and
/// [`DecodeError::Json`] carry.
pub use serde_json;
pub use split::{ReuniteError, SocketeerRx, SocketeerTx};
pub use tokio_tungstenite::tungstenite::{self, Message, Utf8Bytes, http};

use socket_loop::{
    EndBounds, EndSlot, Inbound, LoopChannels, TxChannelPayload, encode_open, normal_close,
    poll_recv_raw, recv_raw, send_close, send_confirmed, socket_loop_split,
};

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio_tungstenite::tungstenite::protocol::CloseFrame;

use futures::{Stream, StreamExt};
use tokio::sync::mpsc;

#[cfg(feature = "tracing")]
use tracing::{debug, info, instrument};
use url::Url;

/// The reply bound when no keepalive timeout sets it. The reply bound is how
/// long a close this side began waits for the peer's reply to its Close, and
/// how long the peer's Close waits for this side's answer to go out, during
/// the handshake and after: the [`Keepalive::timeout`] when one is set,
/// otherwise the larger of the [`Keepalive::every`] interval and this, or
/// this alone without keepalives. An interval or timeout too large to fall
/// due from when the wait begins counts as absent here, so the bound is
/// always reached.
pub const CLOSE_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// A WebSocket client that manages the connection to a WebSocket server.
/// The client can send and receive messages, and will transparently handle protocol messages.
///
/// # Type Parameters
///
/// - `C`: A [`Codec`] that defines the connection's `Tx` and `Rx` types and how
///   they map to WebSocket frames. Use [`JsonCodec`] for the common case,
///   [`MsgPackCodec`] (behind the `msgpack` feature) for `MessagePack`, or
///   [`RawCodec`] to send and receive each [`DataMessage`] as it is.
/// - `Handler`: A [`ConnectionHandler`] for lifecycle hooks (auth, subscriptions).
///   Defaults to [`NoopHandler`] for the simple case.
/// - `CHANNEL_SIZE`: Capacity of the internal mpsc channels between the
///   connection task and the handle. Defaults to 256. A larger buffer absorbs
///   transient consumer slowdowns so backpressure (which holds one frame and
///   relies on keepalives to stay alive) engages only under sustained overload;
///   tune it for your feed's burstiness.
///
#[cfg_attr(feature = "msgpack", doc = "[`MsgPackCodec`]: crate::MsgPackCodec")]
#[cfg_attr(
    not(feature = "msgpack"),
    doc = concat!(
        "[`MsgPackCodec`]: https://docs.rs/socketeer/",
        env!("CARGO_PKG_VERSION"),
        "/socketeer/struct.MsgPackCodec.html"
    )
)]
pub struct Socketeer<C: Codec, Handler = NoopHandler, const CHANNEL_SIZE: usize = 256>
where
    Handler: ConnectionHandler<C>,
{
    url: Url,
    options: ConnectOptions,
    codec: C,
    handler: Handler,
    receiver: Inbound,
    sender: mpsc::Sender<TxChannelPayload>,
    socket_handle: tokio::task::JoinHandle<()>,
    end_slot: Arc<EndSlot>,
}

impl<C: Codec, Handler, const CHANNEL_SIZE: usize> std::fmt::Debug
    for Socketeer<C, Handler, CHANNEL_SIZE>
where
    Handler: ConnectionHandler<C>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socketeer")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Yields each inbound message, decoded, and ends when the connection does,
/// as [`CloseReason`] sets out. The reason is then available from
/// [`Socketeer::close_reason`]. A message that does not decode is yielded as
/// [`RecvError::Decode`], and the stream goes on.
impl<C: Codec + Unpin, Handler, const CHANNEL_SIZE: usize> Stream
    for Socketeer<C, Handler, CHANNEL_SIZE>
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

impl<C, const CHANNEL_SIZE: usize> Socketeer<C, NoopHandler, CHANNEL_SIZE>
where
    C: Codec + Default,
{
    /// Create a `Socketeer` connected to the provided URL with default options.
    /// Once connected, Socketeer manages the underlying WebSocket connection, transparently handling protocol messages.
    /// # Errors
    /// - [`Error::UrlParse`] if `url` cannot be parsed
    /// - [`Error::Connect`] if the request cannot be built or sent, or the
    ///   WebSocket upgrade is refused
    #[cfg_attr(feature = "tracing", instrument)]
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Self::connect_with(url, ConnectOptions::default()).await
    }

    /// Create a `Socketeer` connected to the provided URL with custom connection options.
    /// # Errors
    /// - [`Error::UrlParse`] if `url` cannot be parsed
    /// - [`Error::Connect`] if the request cannot be built or sent, or the
    ///   WebSocket upgrade is refused
    #[cfg_attr(feature = "tracing", instrument(skip(options)))]
    pub async fn connect_with(url: &str, options: ConnectOptions) -> Result<Self, Error> {
        Socketeer::connect_with_codec(url, options, C::default(), NoopHandler).await
    }
}

impl<C, Handler, const CHANNEL_SIZE: usize> Socketeer<C, Handler, CHANNEL_SIZE>
where
    C: Codec,
    Handler: ConnectionHandler<C>,
{
    /// Create a `Socketeer` with an explicit codec and [`ConnectionHandler`].
    ///
    /// The handler's [`ConnectionHandler::on_connected`] method is called after the
    /// WebSocket upgrade completes, before the socket loop starts. This is where
    /// you should perform authentication handshakes and initial subscriptions.
    /// # Errors
    /// - [`Error::UrlParse`] if `url` cannot be parsed
    /// - [`Error::Connect`] if the request cannot be built or sent, or the
    ///   WebSocket upgrade is refused
    /// - The error the handler's [`ConnectionHandler::on_connected`] returns
    /// - [`Error::Closed`] with the [`CloseReason`] if the connection
    ///   ended during `on_connected` (a Close from either side, or a failed
    ///   read or send), even when the handler returned `Ok`
    #[cfg_attr(feature = "tracing", instrument(skip(options, codec, handler)))]
    pub async fn connect_with_codec(
        url: &str,
        options: ConnectOptions,
        codec: C,
        mut handler: Handler,
    ) -> Result<Self, Error> {
        let url = Url::parse(url).map_err(|source| Error::UrlParse {
            url: url.to_string(),
            source,
        })?;

        let request = options.build_request(&url)?;
        let bounds = EndBounds::of(options.keepalive.as_ref());
        #[cfg_attr(not(feature = "tracing"), allow(unused_variables))]
        let (socket, response, last_heard) = stamped::connect(request, bounds.kernel)
            .await
            .map_err(Error::Connect)?;
        #[cfg(feature = "tracing")]
        debug!("Connection Successful, connection info: \n{:#?}", response);

        let (mut sink, mut stream) = socket.split();
        {
            let mut ctx = HandshakeContext::new(&mut sink, &mut stream, &codec, bounds);
            handler.on_connected(&mut ctx).await?;
            // The connection ended during the handshake and the handler
            // carried on: there is no connection to hand over.
            ctx.check_ended()?;
        }

        let (tx_tx, tx_rx) = mpsc::channel::<TxChannelPayload>(CHANNEL_SIZE);
        let (rx_tx, rx_rx) = mpsc::channel::<DataMessage>(CHANNEL_SIZE);
        let end_slot = Arc::<EndSlot>::default();
        let keepalive = options.keepalive.clone();
        // Built before the task, so a task its runtime drops before it first
        // runs still records why its connection ended.
        let channels = LoopChannels::new(Arc::clone(&end_slot), tx_rx, rx_tx);
        let socket_handle = tokio::spawn(async move {
            socket_loop_split(channels, sink, stream, keepalive, bounds, last_heard).await;
        });
        Ok(Socketeer {
            url,
            options,
            codec,
            handler,
            receiver: Inbound::new(rx_rx),
            sender: tx_tx,
            socket_handle,
            end_slot,
        })
    }

    /// Reassemble a `Socketeer` from its parts. Used by
    /// [`SocketeerRx::reunite`](crate::SocketeerRx::reunite).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        url: Url,
        options: ConnectOptions,
        codec: C,
        handler: Handler,
        receiver: Inbound,
        sender: mpsc::Sender<TxChannelPayload>,
        socket_handle: tokio::task::JoinHandle<()>,
        end_slot: Arc<EndSlot>,
    ) -> Self {
        Self {
            url,
            options,
            codec,
            handler,
            receiver,
            sender,
            socket_handle,
            end_slot,
        }
    }

    /// Why the connection ended, or [`None`] while it is still open.
    ///
    /// A [`Stream`] consumer can call this after the stream
    /// ends to learn the [`CloseReason`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use futures::StreamExt;
    /// use socketeer::{RawCodec, Socketeer};
    ///
    /// # async fn run() -> Result<(), socketeer::Error> {
    /// let mut socketeer: Socketeer<RawCodec> = Socketeer::connect("ws://localhost:8080").await?;
    /// while let Some(message) = socketeer.next().await {
    ///     match message {
    ///         Ok(message) => println!("{message:?}"),
    ///         // An end that was not graceful arrives as one last error.
    ///         Err(error) => eprintln!("{error}"),
    ///     }
    /// }
    /// // The stream has ended, so the connection has, and the reason is set.
    /// if let Some(reason) = socketeer.close_reason() {
    ///     if reason.is_graceful() {
    ///         println!("closed: {reason}");
    ///     } else if let Some(cause) = std::error::Error::source(&reason) {
    ///         // Messages leave the underlying error to the source chain.
    ///         eprintln!("ended: {reason}: {cause}");
    ///     } else {
    ///         eprintln!("ended: {reason}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.end_slot.reason()
    }

    /// Wait for the next message from the WebSocket connection, decoded by the
    /// connection's [`Codec`].
    ///
    /// # Errors
    ///
    /// - [`RecvError::Closed`] once the connection has ended and the frames received
    ///   before the end have been delivered, with its [`CloseReason`]
    /// - [`RecvError::Decode`] with the [`DecodeError`] [`Codec::decode`] returns, if the message does not decode
    #[cfg_attr(feature = "tracing", instrument(skip(self)))]
    pub async fn next_message(&mut self) -> Result<C::Rx, RecvError> {
        let message = recv_raw(&mut self.receiver, &self.end_slot).await?;
        Ok(self.codec.decode(message)?)
    }

    /// Encode and send a message via the connection's [`Codec`].
    /// This function will wait for the message to be sent before returning.
    ///
    /// # Errors
    ///
    /// - [`SendError::Encode`] with the [`EncodeError`] [`Codec::encode`] returns, if the value does not encode while the connection is open
    /// - [`SendError::Closed`] once the connection has ended, with its [`CloseReason`]
    /// - [`SendError::Closing`] at once, once this side began closing
    #[cfg_attr(feature = "tracing", instrument(skip(self, message)))]
    pub async fn send(&self, message: C::Tx) -> Result<(), SendError> {
        let encoded = encode_open(self.end_slot.ensure_open(), &self.codec, &message)?;
        Ok(self.send_raw(encoded.into()).await?)
    }

    /// Receive the next [`DataMessage`] from the WebSocket connection without
    /// running the codec.
    ///
    /// Useful to handle a message that the codec would reject.
    ///
    /// # Errors
    ///
    /// - The connection's [`CloseReason`] once it has ended and the frames received
    ///   before the end have been delivered
    pub async fn next_raw_message(&mut self) -> Result<DataMessage, CloseReason> {
        recv_raw(&mut self.receiver, &self.end_slot).await
    }

    /// Send a raw [`Message`] to the WebSocket connection without running the codec.
    ///
    /// Useful for sending control frames or pre-encoded payloads. A
    /// [`Message::Close`] sent this way begins this side's close and returns
    /// once the frame is written, without waiting for the peer's reply; a
    /// later [`Self::close`] waits for the connection's end and reports it.
    /// To close with a code of your own and learn how it ended in one call,
    /// use [`Self::close_with`]. A connection that has already ended,
    /// gracefully or not, is an error.
    ///
    /// # Errors
    ///
    /// - [`SendRawError::Closed`] once the connection has ended, with its
    ///   [`CloseReason`]
    /// - [`SendRawError::Closing`] at once, once this side began closing (a
    ///   [`Message::Close`] sent here begins it)
    pub async fn send_raw(&self, message: Message) -> Result<(), SendRawError> {
        send_confirmed(&self.sender, &self.end_slot, message).await
    }

    /// Consume self, closing down any remaining send/receive, and return a new Socketeer instance if successful.
    /// This function attempts to close the connection gracefully before returning,
    /// but will not return an error if the connection is already closed,
    /// as its intended use is to re-establish a failed connection.
    ///
    /// The old connection is closed as [`Self::close`] closes it, and let go
    /// of before connecting again; inbound frames not yet read are
    /// discarded. The handler's [`ConnectionHandler::on_reconnecting`] is
    /// then called with how it ended, and [`ConnectionHandler::on_connected`]
    /// after reconnecting.
    /// The keepalive timeout does not bound reconnecting; see
    /// [`Keepalive::timeout`].
    ///
    /// # Errors
    /// - Any error [`Socketeer::connect_with_codec`] returns, for the new
    ///   connection
    pub async fn reconnect(self) -> Result<Self, Error> {
        let url = self.url.as_str().to_owned();
        let options = self.options.clone();
        let codec = self.codec;
        let mut handler = self.handler;
        #[cfg(feature = "tracing")]
        info!("Reconnecting");
        // Close the old connection and let go of it, but don't fail if it
        // has already ended.
        match shut_down(
            &self.sender,
            &self.end_slot,
            self.receiver,
            self.socket_handle,
            normal_close(),
        )
        .await
        {
            Ok(()) => (),
            #[allow(unused_variables)]
            Err(e) => {
                #[cfg(feature = "tracing")]
                debug!("Socket loop already stopped during reconnect: {}", e);
            }
        }
        handler.on_reconnecting(self.end_slot.ended_reason()).await;
        Self::connect_with_codec(&url, options, codec, handler).await
    }

    /// Close the WebSocket connection and wait for it to end: it succeeds
    /// when the peer answers, or closed first. The Close carries
    /// [`CloseCode::Normal`](tungstenite::protocol::frame::coding::CloseCode::Normal);
    /// [`Self::close_with`] sends one of your own, and is otherwise this.
    ///
    /// The Close follows any frame already queued. The close waits for the
    /// peer's reply to this side's Close, within the reply bound (see
    /// [`CLOSE_REPLY_TIMEOUT`]), which starts when the close begins. The
    /// bound covers frames queued ahead of the Close, a write the peer has
    /// stopped taking, and the reply. The connection ends
    /// [`CloseReason::Local`] when the peer answers; how it ends otherwise is
    /// set out under [`CloseReason::CloseUnanswered`]. A close dropped before
    /// it returns still ends the connection within the bound. Inbound frames
    /// not yet read are discarded, since this consumes the handle that would
    /// read them.
    ///
    /// # Errors
    /// - The connection's [`CloseReason`] if it did not end gracefully (the
    ///   reason is not [`is_graceful`](CloseReason::is_graceful)), such as
    ///   [`CloseReason::CloseUnanswered`]. A close the peer made first
    ///   succeeds.
    pub async fn close(self) -> Result<(), CloseReason> {
        self.close_with(normal_close()).await
    }

    /// Close the connection as [`Self::close`] does, with `frame` as this
    /// side's Close: a close code and reason of your own. A close already
    /// under way (a raw Close sent earlier) is joined, and `frame` is not
    /// sent.
    ///
    /// # Arguments
    ///
    /// * `frame` - the Close to send. RFC 6455 limits its reason to 123
    ///   bytes and its code to those
    ///   [`CloseCode::is_allowed`](tungstenite::protocol::frame::coding::CloseCode::is_allowed)
    ///   accepts; a frame breaking either rule is sent as is, and the peer
    ///   may reject it
    ///
    /// # Errors
    /// - As [`Self::close`]
    #[cfg_attr(feature = "tracing", instrument(skip(self)))]
    pub async fn close_with(self, frame: CloseFrame) -> Result<(), CloseReason> {
        #[cfg(feature = "tracing")]
        debug!("Closing Connection");
        shut_down(
            &self.sender,
            &self.end_slot,
            self.receiver,
            self.socket_handle,
            frame,
        )
        .await
    }
}

/// Close the connection from a handle that reads no more, and wait for its
/// loop to let go of the socket. Frames still arriving are discarded, so they
/// hold back neither the Close nor, once it is out, the peer's reply.
async fn shut_down(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    mut receiver: Inbound,
    socket_handle: tokio::task::JoinHandle<()>,
    frame: CloseFrame,
) -> Result<(), CloseReason> {
    let closed = tokio::select! {
        closed = send_close(sender, end_slot, frame) => closed,
        () = receiver.discard() => unreachable!("discarding never ends"),
    };
    drop(receiver);
    // The close returns once the connection has ended; wait for the loop to
    // let go of the socket too. A loop its runtime cancelled has already
    // recorded Dropped, so its join error adds nothing.
    let _ = socket_handle.await;
    closed
}

impl<C, Handler, const CHANNEL_SIZE: usize> Socketeer<C, Handler, CHANNEL_SIZE>
where
    C: Codec + Clone,
    Handler: ConnectionHandler<C>,
{
    /// Split into an owned, cloneable send half and an owned receive half.
    ///
    /// A pure move — no new tasks are spawned and the existing channels are
    /// reused. The codec is cloned into both halves (the send half encodes,
    /// the receive half decodes). Recombine with
    /// [`SocketeerRx::reunite`](crate::SocketeerRx::reunite).
    #[must_use]
    pub fn split(self) -> (SocketeerTx<C>, SocketeerRx<C, Handler, CHANNEL_SIZE>) {
        let tx = SocketeerTx {
            sender: self.sender,
            codec: self.codec.clone(),
            end_slot: Arc::clone(&self.end_slot),
        };
        let rx = SocketeerRx {
            receiver: self.receiver,
            codec: self.codec,
            end_slot: self.end_slot,
            socket_handle: self.socket_handle,
            url: self.url,
            options: self.options,
            handler: self.handler,
        };
        (tx, rx)
    }
}
