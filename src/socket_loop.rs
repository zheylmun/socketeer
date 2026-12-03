//! Internal background task that owns the split WebSocket stream and mediates
//! between the public [`crate::Socketeer`] handle and the network.
//!
//! The handle never touches the socket directly. It communicates with this loop
//! exclusively through the mpsc channels set up in
//! [`crate::Socketeer::connect_with_codec`]: outgoing frames arrive as
//! [`TxChannelPayload`] on the tx channel, and incoming data frames are pushed
//! onto the rx channel. Protocol frames (ping/pong/close) are handled here and
//! never surface to the consumer.

use bytes::Bytes;
use futures::{SinkExt, StreamExt, stream::SplitSink, stream::SplitStream};
use std::future::pending;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::{
    net::TcpStream,
    select,
    sync::{mpsc, mpsc::error::TrySendError, oneshot},
    time::sleep,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{
        self, Message, Utf8Bytes,
        protocol::{
            CloseFrame,
            frame::coding::{Control, OpCode},
        },
    },
};

#[cfg(feature = "tracing")]
use tracing::{error, info, instrument, trace};

use crate::{CloseReason, Error};

/// A frame to send, paired with a one-shot the loop uses to report the result
/// of the underlying `sink.send`. `None` for fire-and-forget sends.
#[derive(Debug)]
pub(crate) struct TxChannelPayload {
    pub(crate) message: Message,
    pub(crate) response_tx: Option<oneshot::Sender<Result<(), CloseReason>>>,
}

/// The concrete `WebSocketStream` type the mock-server handlers operate on.
/// Re-exported so downstream code can write custom servers for
/// [`get_mock_address`](crate::get_mock_address).
pub type WebSocketStreamType = WebSocketStream<MaybeTlsStream<TcpStream>>;
type SocketSink = SplitSink<WebSocketStreamType, Message>;
type SocketStream = SplitStream<WebSocketStreamType>;

enum LoopState {
    Running,
    Ended(End),
}

impl LoopState {
    /// The connection ended for `reason`, owing nothing else.
    fn ended(reason: CloseReason) -> Self {
        Self::Ended(End {
            reason,
            failed_send: None,
        })
    }
}

/// How the loop ended, and what it still owes once the reason is recorded.
struct End {
    reason: CloseReason,
    /// A confirmed send whose failure ended the connection.
    failed_send: Option<oneshot::Sender<Result<(), CloseReason>>>,
}

impl End {
    /// Settle the end: record the reason, then answer the failed send and
    /// release the socket and both channels. A frame held under backpressure
    /// stays in the [`EndSlot`], for the receiver to take after the channel.
    fn finish(
        self,
        closed_here: bool,
        end_slot: &EndSlot,
        outgoing: mpsc::Receiver<TxChannelPayload>,
        inbound: mpsc::Sender<Message>,
        socket: (SocketSink, SocketStream),
    ) {
        let reason = final_reason(self.reason, closed_here);
        end_slot.record(reason.clone(), outgoing);
        if let Some(response_tx) = self.failed_send {
            let _ = response_tx.send(Err(reason));
        }
        drop(socket);
        drop(inbound);
    }
}

/// Where the loop records why the connection ended, shared by every handle.
/// [`EndSlot::record`] is its only writer of the reason, and keeps the first.
/// It also keeps the one inbound frame the loop holds while the receive
/// buffer is full, so the frame outlives the loop if the loop is dropped.
#[derive(Debug, Default)]
pub(crate) struct EndSlot {
    reason: Mutex<Option<CloseReason>>,
    held: Mutex<Option<Message>>,
}

impl EndSlot {
    fn lock(&self) -> MutexGuard<'_, Option<CloseReason>> {
        self.reason.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn held(&self) -> MutexGuard<'_, Option<Message>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record `reason`, unless one is already recorded, and close `outgoing`
    /// in the same step, so no send can see the reason and still be queued;
    /// then release what is still queued, answering it with the reason.
    fn record(&self, reason: CloseReason, mut outgoing: mpsc::Receiver<TxChannelPayload>) {
        {
            let mut slot = self.lock();
            slot.get_or_insert(reason);
            outgoing.close();
        }
        drop(outgoing);
    }

    /// Why the connection ended, once the loop has recorded it.
    pub(crate) fn reason(&self) -> Option<CloseReason> {
        self.lock().clone()
    }

    /// The recorded reason as an error once the connection has ended, so a
    /// send reports the end before its value is encoded.
    pub(crate) fn ensure_open(&self) -> Result<(), CloseReason> {
        self.reason().map_or(Ok(()), Err)
    }

    /// The reason every handle reports once the connection has ended.
    fn ended_reason(&self) -> CloseReason {
        // A reason is recorded before either channel closes (`End::finish`,
        // or `LoopChannels` when the loop is dropped), so a handle that saw a
        // channel close finds one; `Dropped` only keeps this total.
        self.reason().unwrap_or(CloseReason::Dropped)
    }
}

/// The loop's ends of both channels, bound to the slot they report through.
/// If the loop is dropped before it settles its end, as when its runtime shuts
/// down, dropping this records [`CloseReason::Dropped`] (or
/// [`CloseReason::Local`], once this side's Close has gone out) before either
/// channel closes, so no handle finds a closed channel without a reason.
pub(crate) struct LoopChannels {
    end_slot: Arc<EndSlot>,
    outgoing: Option<mpsc::Receiver<TxChannelPayload>>,
    inbound: Option<mpsc::Sender<Message>>,
    /// A Close has gone out, so the close that ends the connection is ours.
    closed_here: bool,
}

impl LoopChannels {
    pub(crate) fn new(
        end_slot: Arc<EndSlot>,
        outgoing: mpsc::Receiver<TxChannelPayload>,
        inbound: mpsc::Sender<Message>,
    ) -> Self {
        Self {
            end_slot,
            outgoing: Some(outgoing),
            inbound: Some(inbound),
            closed_here: false,
        }
    }
}

impl Drop for LoopChannels {
    fn drop(&mut self) {
        // Still held only if the loop never reached `End::finish`.
        if let Some(outgoing) = self.outgoing.take() {
            self.end_slot.record(
                final_reason(CloseReason::Dropped, self.closed_here),
                outgoing,
            );
        }
    }
}

/// Enqueue a frame and await the loop's result for this specific send.
pub(crate) async fn send_confirmed(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    message: Message,
) -> Result<(), CloseReason> {
    let (tx, rx) = oneshot::channel::<Result<(), CloseReason>>();
    sender
        .send(TxChannelPayload {
            message,
            response_tx: Some(tx),
        })
        .await
        .map_err(|_| end_slot.ended_reason())?;
    if let Ok(result) = rx.await {
        return result;
    }
    // The loop let go of this send without answering: it ended, or its
    // runtime dropped it mid-send. Either way the outgoing channel closes in
    // the step that records the reason, so wait for that.
    sender.closed().await;
    Err(end_slot.ended_reason())
}

/// Enqueue a frame without awaiting the loop's per-send result. Applies
/// backpressure (awaits channel capacity) but returns `Ok` as soon as the
/// frame is queued; a socket-send failure ends the connection instead.
pub(crate) async fn send_unconfirmed(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    message: Message,
) -> Result<(), CloseReason> {
    sender
        .send(TxChannelPayload {
            message,
            response_tx: None,
        })
        .await
        .map_err(|_| end_slot.ended_reason())
}

/// Send a close frame via the tx channel and wait for confirmation. A
/// connection that ends gracefully, by either side, counts as closed.
pub(crate) async fn send_close(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
) -> Result<(), CloseReason> {
    let close = Message::Close(Some(CloseFrame {
        code: tungstenite::protocol::frame::coding::CloseCode::Normal,
        reason: Utf8Bytes::from_static("Closing Connection"),
    }));
    match send_confirmed(sender, end_slot, close).await {
        Err(reason) if reason.is_graceful() => Ok(()),
        result => result,
    }
}

/// The consumer's end of the inbound channel. Remembers whether its `Stream`
/// has reported the end, so the stream ends after one error.
#[derive(Debug)]
pub(crate) struct Inbound {
    channel: mpsc::Receiver<Message>,
    reported: bool,
}

impl Inbound {
    pub(crate) fn new(channel: mpsc::Receiver<Message>) -> Self {
        Self {
            channel,
            reported: false,
        }
    }
}

/// Await the next inbound data frame, or the recorded reason once the channel
/// has closed. The async counterpart
/// to [`send_confirmed`]: both honor the same contract so the handle and its
/// split half share one receive path.
pub(crate) async fn recv_raw(
    inbound: &mut Inbound,
    end_slot: &EndSlot,
) -> Result<Message, CloseReason> {
    match inbound.channel.recv().await {
        Some(message) => {
            #[cfg(feature = "tracing")]
            trace!("Received message: {:?}", message);
            Ok(message)
        }
        None => end_slot
            .held()
            .take()
            .ok_or_else(|| end_slot.ended_reason()),
    }
}

/// Poll for the next inbound data frame, for `Stream` implementations; the
/// polling counterpart to [`recv_raw`]. `inbound` remembers whether the end
/// has been reported, so the stream ends after one error.
pub(crate) fn poll_recv_raw(
    inbound: &mut Inbound,
    end_slot: &EndSlot,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<Message, Error>>> {
    match inbound.channel.poll_recv(cx) {
        Poll::Ready(Some(message)) => Poll::Ready(Some(Ok(message))),
        Poll::Ready(None) => {
            let held = end_slot.held().take();
            Poll::Ready(match held {
                Some(message) => Some(Ok(message)),
                None if inbound.reported => None,
                None => {
                    inbound.reported = true;
                    match end_slot.ended_reason() {
                        reason if reason.is_graceful() => None,
                        reason => Some(Err(reason.into())),
                    }
                }
            })
        }
        Poll::Pending => Poll::Pending,
    }
}

/// Resolves after `interval`, or never when keepalives are disabled.
async fn keepalive_due(interval: Option<Duration>) {
    match interval {
        Some(interval) => sleep(interval).await,
        None => pending().await,
    }
}

/// Run the connection until it ends, then settle the end.
///
/// An inbound data frame goes straight to the consumer when the receive
/// buffer has room. When it is full, the loop holds that one frame in the
/// [`EndSlot`] and stops reading the socket until there is room, while still
/// sending outgoing frames and keepalives: unread bytes stay in the TCP
/// buffer (end-to-end backpressure), memory is bounded to the one frame, and
/// it is delivered before the next is read. Held in the [`EndSlot`], the frame
/// survives the loop being dropped; if the connection ends meanwhile, it
/// stays there for the receiver to take once the channel has drained.
#[cfg_attr(
    feature = "tracing",
    instrument(skip(channels, keepalive_interval, keepalive_message))
)]
pub(crate) async fn socket_loop_split(
    mut channels: LoopChannels,
    mut sink: SocketSink,
    mut stream: SocketStream,
    keepalive_interval: Option<Duration>,
    keepalive_message: Option<Message>,
) {
    let (Some(receiver), Some(sender)) = (channels.outgoing.as_mut(), channels.inbound.as_ref())
    else {
        unreachable!("the loop's channels are released only by End::finish");
    };
    let closed_here = &mut channels.closed_here;
    let end_slot = &channels.end_slot;
    // A frame waits in `end_slot` for room in the receive buffer.
    let mut holding = false;
    let end = loop {
        let state = select! {
            outgoing_message = receiver.recv() => {
                send_outgoing(outgoing_message, &mut sink, closed_here).await
            },
            incoming_message = stream.next(), if !holding => {
                match handle_incoming(incoming_message, &mut sink).await {
                    Incoming::State(s) => s,
                    Incoming::Data(frame) => match sender.try_send(frame) {
                        Ok(()) => LoopState::Running,
                        Err(TrySendError::Closed(_)) => LoopState::ended(CloseReason::Dropped),
                        Err(TrySendError::Full(frame)) => {
                            #[cfg(feature = "tracing")]
                            trace!("Receive buffer full; holding frame and applying backpressure");
                            *end_slot.held() = Some(frame);
                            holding = true;
                            LoopState::Running
                        }
                    },
                }
            },
            permit = sender.reserve(), if holding => {
                holding = false;
                match permit {
                    Ok(permit) => {
                        if let Some(frame) = end_slot.held().take() {
                            permit.send(frame);
                        }
                        LoopState::Running
                    }
                    Err(_) => LoopState::ended(CloseReason::Dropped),
                }
            },
            () = keepalive_due(keepalive_interval) => send_keepalive(&mut sink, keepalive_message.as_ref(), closed_here).await,
        };
        if let LoopState::Ended(end) = state {
            break end;
        }
    };
    let (Some(outgoing), Some(inbound)) = (channels.outgoing.take(), channels.inbound.take())
    else {
        unreachable!("the loop's channels are released only by End::finish");
    };
    let end_slot = Arc::clone(&channels.end_slot);
    end.finish(
        channels.closed_here,
        &end_slot,
        outgoing,
        inbound,
        (sink, stream),
    );
}

/// Whether `message` is a Close, including one built as a raw close frame.
pub(crate) fn is_close(message: &Message) -> bool {
    match message {
        Message::Close(_) => true,
        Message::Frame(frame) => frame.header().opcode == OpCode::Control(Control::Close),
        _ => false,
    }
}

/// A close whose Close went out ends as this side's, however the wait for the
/// reply ended. Before its Close goes out, whatever ends the connection first
/// is the reason.
fn final_reason(reason: CloseReason, closed_here: bool) -> CloseReason {
    if closed_here {
        CloseReason::Local
    } else {
        reason
    }
}

/// Send a consumer's frame, and note a Close once it is sent.
#[cfg_attr(feature = "tracing", instrument)]
async fn send_outgoing(
    message: Option<TxChannelPayload>,
    sink: &mut SocketSink,
    closed_here: &mut bool,
) -> LoopState {
    if let Some(message) = message {
        #[cfg(feature = "tracing")]
        trace!("Sending message: {:?}", message);
        let close = is_close(&message.message);
        match sink.send(message.message).await {
            Ok(()) => {
                *closed_here |= close;
                // A caller that stopped waiting for the result (a cancelled
                // send) has not dropped its handle, so the connection carries on.
                if let Some(response_tx) = message.response_tx {
                    let _ = response_tx.send(Ok(()));
                }
                LoopState::Running
            }
            Err(e) => {
                let reason = CloseReason::Socket(Arc::new(e));
                LoopState::Ended(End {
                    reason,
                    failed_send: message.response_tx,
                })
            }
        }
    } else {
        #[cfg(feature = "tracing")]
        error!("Socketeer dropped without closing connection");
        LoopState::ended(CloseReason::Dropped)
    }
}

enum Incoming {
    State(LoopState),
    Data(Message),
}

#[cfg_attr(feature = "tracing", instrument)]
async fn handle_incoming(
    message: Option<Result<Message, tungstenite::Error>>,
    sink: &mut SocketSink,
) -> Incoming {
    const PONG_BYTES: Bytes = Bytes::from_static(b"pong");
    match message {
        Some(Ok(message)) => match message {
            Message::Ping(_) => Incoming::State(match sink.send(Message::Pong(PONG_BYTES)).await {
                Ok(()) => LoopState::Running,
                Err(e) => {
                    #[cfg(feature = "tracing")]
                    error!("Error sending Pong: {:?}", e);
                    LoopState::ended(CloseReason::Socket(Arc::new(e)))
                }
            }),
            Message::Close(frame) => {
                // The peer's Close ended the connection, however the reply goes.
                #[cfg_attr(not(feature = "tracing"), allow(unused_variables))]
                if let Err(e) = sink.close().await {
                    #[cfg(feature = "tracing")]
                    error!("Error answering the peer's Close: {:?}", e);
                }
                Incoming::State(LoopState::ended(CloseReason::Peer { frame }))
            }
            Message::Text(_) | Message::Binary(_) => Incoming::Data(message),
            _ => Incoming::State(LoopState::Running),
        },
        Some(Err(e)) => {
            #[cfg(feature = "tracing")]
            error!("Error receiving message: {:?}", e);
            Incoming::State(LoopState::ended(CloseReason::Socket(Arc::new(e))))
        }
        None => {
            #[cfg(feature = "tracing")]
            info!("Websocket Closed, closing rx channel");
            Incoming::State(LoopState::ended(CloseReason::Peer { frame: None }))
        }
    }
}

#[cfg_attr(feature = "tracing", instrument)]
async fn send_keepalive(
    sink: &mut SocketSink,
    custom_message: Option<&Message>,
    closed_here: &mut bool,
) -> LoopState {
    let message = if let Some(custom) = custom_message {
        #[cfg(feature = "tracing")]
        trace!("Timeout waiting for message, sending custom keepalive");
        custom.clone()
    } else {
        #[cfg(feature = "tracing")]
        trace!("Timeout waiting for message, sending Ping");
        Message::Ping(Bytes::new())
    };
    let close = is_close(&message);
    match sink.send(message).await {
        Ok(()) => {
            // A Close sent as the keepalive begins this side's close.
            *closed_here |= close;
            LoopState::Running
        }
        Err(e) => {
            #[cfg(feature = "tracing")]
            error!("Error sending keepalive: {:?}", e);
            LoopState::ended(CloseReason::Socket(Arc::new(e)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stand in for a socket loop that records `reason` and exits while a
    /// payload is still queued in its tx channel, dropping it unanswered.
    async fn exit_with_queued_payload(
        receiver: mpsc::Receiver<TxChannelPayload>,
        end_slot: Arc<EndSlot>,
        reason: CloseReason,
    ) {
        while receiver.is_empty() {
            tokio::task::yield_now().await;
        }
        end_slot.record(reason, receiver);
    }

    fn failed() -> CloseReason {
        CloseReason::Socket(Arc::new(tungstenite::Error::ConnectionClosed))
    }

    #[tokio::test]
    async fn send_confirmed_returns_the_reason_when_payload_is_dropped() {
        let (sender, receiver) = mpsc::channel(4);
        let end_slot = Arc::<EndSlot>::default();
        let exited = tokio::spawn(exit_with_queued_payload(
            receiver,
            Arc::clone(&end_slot),
            CloseReason::Dropped,
        ));
        let result = send_confirmed(&sender, &end_slot, Message::text("queued")).await;
        exited.await.unwrap();
        assert!(matches!(result, Err(CloseReason::Dropped)));
    }

    /// A raw Close is a plain send: a graceful end while it is queued is
    /// still the end, as it is once the channel has closed.
    #[tokio::test]
    async fn a_raw_close_queued_at_a_graceful_end_reports_the_end() {
        let (sender, receiver) = mpsc::channel(4);
        let end_slot = Arc::<EndSlot>::default();
        let exited = tokio::spawn(exit_with_queued_payload(
            receiver,
            Arc::clone(&end_slot),
            CloseReason::Local,
        ));
        let result = send_confirmed(&sender, &end_slot, Message::Close(None)).await;
        exited.await.unwrap();
        assert!(matches!(result, Err(CloseReason::Local)));
    }

    /// A close method succeeds when its Close was queued at a graceful end.
    #[tokio::test]
    async fn send_close_succeeds_when_queued_at_a_graceful_end() {
        let (sender, receiver) = mpsc::channel(4);
        let end_slot = Arc::<EndSlot>::default();
        let exited = tokio::spawn(exit_with_queued_payload(
            receiver,
            Arc::clone(&end_slot),
            CloseReason::Peer { frame: None },
        ));
        let result = send_close(&sender, &end_slot).await;
        exited.await.unwrap();
        assert!(result.is_ok(), "got {result:?}");
    }

    #[tokio::test]
    async fn send_close_returns_the_reason_when_payload_is_dropped() {
        let (sender, receiver) = mpsc::channel(4);
        let end_slot = Arc::<EndSlot>::default();
        let exited = tokio::spawn(exit_with_queued_payload(
            receiver,
            Arc::clone(&end_slot),
            failed(),
        ));
        let result = send_close(&sender, &end_slot).await;
        exited.await.unwrap();
        assert!(matches!(result, Err(CloseReason::Socket(_))));
    }

    #[test]
    fn a_socket_failure_stays_in_the_source_chain() {
        use std::error::Error as _;
        let error = Error::Closed {
            reason: CloseReason::Socket(Arc::new(tungstenite::Error::ConnectionClosed)),
        };
        let reason = error.source().expect("the reason is the source");
        let socket = reason
            .source()
            .expect("the socket error is the reason's source");
        assert!(socket.is::<tungstenite::Error>());
        assert!(CloseReason::Dropped.source().is_none());
    }

    /// Each message in the chain is printed once: a `Display` leaves its
    /// source to the chain.
    #[test]
    fn a_display_does_not_repeat_its_source() {
        let error = Error::Closed {
            reason: CloseReason::Socket(Arc::new(tungstenite::Error::ConnectionClosed)),
        };
        assert_eq!(error.to_string(), "WebSocket closed");
        let Error::Closed { reason } = &error else {
            unreachable!()
        };
        assert_eq!(reason.to_string(), "socket failed");
        let connect = Error::Connect(tungstenite::Error::ConnectionClosed);
        assert_eq!(connect.to_string(), "WebSocket connect failed");
        let codec = Error::Codec("bad payload".into());
        assert_eq!(codec.to_string(), "Codec error");
    }

    #[test]
    fn only_a_close_by_either_side_is_graceful() {
        assert!(CloseReason::Local.is_graceful());
        assert!(CloseReason::Peer { frame: None }.is_graceful());
        assert!(!failed().is_graceful());
        assert!(!CloseReason::Dropped.is_graceful());
    }

    #[test]
    fn every_caller_sees_the_reason() {
        for reason in [failed(), CloseReason::Dropped] {
            let slot = EndSlot::default();
            let (_sender, outgoing) = mpsc::channel(1);
            slot.record(reason, outgoing);
            let first = slot.ended_reason().to_string();
            for _ in 0..3 {
                assert_eq!(slot.ended_reason().to_string(), first);
            }
        }
    }

    #[test]
    fn the_first_recorded_reason_stays() {
        let slot = EndSlot::default();
        slot.record(CloseReason::Local, mpsc::channel(1).1);
        slot.record(failed(), mpsc::channel(1).1);
        assert!(matches!(slot.reason(), Some(CloseReason::Local)));
    }
}
