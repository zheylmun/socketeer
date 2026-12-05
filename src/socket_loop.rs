//! Internal background task that owns the split WebSocket stream and mediates
//! between the public [`crate::Socketeer`] handle and the network.
//!
//! The handle never touches the socket directly. It communicates with this loop
//! exclusively through the mpsc channels set up in
//! [`crate::Socketeer::connect_with_codec`]: outgoing frames arrive as
//! [`TxChannelPayload`] on the tx channel, and incoming data frames are pushed
//! onto the rx channel. Protocol frames (ping/pong/close) are handled here and
//! never surface to the consumer.

use futures::{FutureExt, SinkExt, StreamExt, stream::SplitSink, stream::SplitStream};
use std::collections::VecDeque;
use std::future::{pending, poll_fn};
use std::io::ErrorKind;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::{
    select,
    sync::{
        Notify, mpsc,
        mpsc::error::{SendError as ChannelClosed, TrySendError},
        oneshot,
    },
    task::coop,
    time::{Instant, error::Elapsed, sleep_until, timeout_at},
};
use tokio_tungstenite::tungstenite::{
    self, Message, Utf8Bytes,
    protocol::{
        CloseFrame,
        frame::coding::{Control, OpCode},
    },
};

#[cfg(feature = "tracing")]
use tracing::{error, instrument, trace};

use crate::stamped::{ClientSocket, LastHeard, kernel_bound};
use crate::{
    CLOSE_REPLY_TIMEOUT, CloseReason, Codec, DataMessage, Keepalive, KeepaliveMessage, RecvError,
    SendError, SendRawError,
};

/// A frame to send, paired with a one-shot the loop uses to report the result
/// of the underlying `sink.send`. `None` for fire-and-forget sends.
#[derive(Debug)]
pub(crate) struct TxChannelPayload {
    pub(crate) message: Message,
    pub(crate) response_tx: Option<oneshot::Sender<Result<(), SendRawError>>>,
}

pub(crate) type SocketSink = SplitSink<ClientSocket, Message>;
pub(crate) type SocketStream = SplitStream<ClientSocket>;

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
    /// A confirmed send the end left unfinished or failed.
    failed_send: Option<oneshot::Sender<Result<(), SendRawError>>>,
}

/// Where the loop records why the connection ended, shared by every handle.
/// [`EndSlot::record`] is its only writer of the reason, and keeps the first.
/// It also keeps the one inbound frame the loop holds while the receive
/// buffer is full, so the frame outlives the loop if the loop is dropped.
#[derive(Debug, Default)]
pub(crate) struct EndSlot {
    state: Mutex<SlotState>,
    held: Mutex<Option<DataMessage>>,
    /// Signalled when a handle begins this side's Close, before it waits for
    /// room in the channel, so the reply bound starts then, even while the
    /// loop is behind a blocked write.
    close_begun: Notify,
}

/// What the [`EndSlot`]'s one lock guards, so a send checks both at once.
#[derive(Debug, Default)]
struct SlotState {
    /// Why the connection ended, once the loop has recorded it.
    reason: Option<CloseReason>,
    /// A handle has begun this side's Close, so nothing more may be sent.
    closing: bool,
}

impl EndSlot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn held(&self) -> MutexGuard<'_, Option<DataMessage>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record `reason`, unless one is already recorded, and close `outgoing`
    /// in the same step, so no send can see the reason and still be queued;
    /// then release what is still queued, answering it with the reason.
    fn record(&self, reason: CloseReason, outgoing: &mut mpsc::Receiver<TxChannelPayload>) {
        {
            let mut slot = self.lock();
            slot.reason.get_or_insert(reason);
            outgoing.close();
        }
        while outgoing.try_recv().is_ok() {}
    }

    /// Why the connection ended, once the loop has recorded it.
    pub(crate) fn reason(&self) -> Option<CloseReason> {
        self.lock().reason.clone()
    }

    /// Whether handles going now abandon the connection: no handle has
    /// begun this side's Close. The loop learns of a close from
    /// [`EndSlot::close_begun`], but a handle dropped after beginning it may
    /// reach the loop first, so the slot is asked too.
    fn abandoned(&self, phase: ClosePhase) -> bool {
        phase.is_open() && !self.lock().closing
    }

    /// What a send is refused with before its value is encoded: the recorded
    /// reason once the connection has ended, or [`SendRawError::Closing`]
    /// once this side's close has begun, as [`enqueue`] would refuse it.
    pub(crate) fn ensure_open(&self) -> Result<(), SendRawError> {
        let slot = self.lock();
        match &slot.reason {
            Some(reason) => Err(reason.clone().into()),
            None if slot.closing => Err(SendRawError::Closing),
            None => Ok(()),
        }
    }

    /// The reason every handle reports once the connection has ended.
    pub(crate) fn ended_reason(&self) -> CloseReason {
        // A reason is recorded before either channel closes (`LoopChannels`
        // records before it releases them), so a handle that saw a channel
        // close finds one; `Dropped` only keeps this total.
        self.reason().unwrap_or(CloseReason::Dropped)
    }
}

/// Encode `value` for a typed send, once `open` says the connection has not
/// ended, so a send reports the end before its value is encoded. The one
/// check-then-encode step the typed sends share.
pub(crate) fn encode_open<C: Codec, E>(
    open: Result<(), E>,
    codec: &C,
    value: &C::Tx,
) -> Result<DataMessage, SendError>
where
    SendError: From<E>,
{
    open?;
    Ok(codec.encode(value)?)
}

/// How far this side's close has gone, as the loop sees it.
#[derive(Clone, Copy, Debug)]
enum ClosePhase {
    /// No Close from this side yet.
    Open,
    /// A handle has begun this side's Close.
    Closing {
        /// When the close ends if the peer has not answered: the reply bound
        /// after the Close was begun, covering the frames queued ahead of
        /// it, its own write and the reply, so nothing the peer does
        /// postpones it.
        reply_by: Option<Instant>,
        /// The Close has gone out, so the close that ends the connection is
        /// this side's.
        sent: bool,
    },
}

impl ClosePhase {
    fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }

    fn sent(self) -> bool {
        matches!(self, Self::Closing { sent: true, .. })
    }

    /// The end of a close the peer has not answered.
    fn unanswered(self) -> CloseReason {
        CloseReason::CloseUnanswered { sent: self.sent() }
    }

    /// `by`, or the close's reply bound when that comes first, since nothing
    /// the peer does postpones it.
    fn no_later_than_reply(self, by: Option<Instant>) -> Option<Instant> {
        match self {
            Self::Closing {
                reply_by: Some(reply_by),
                ..
            } => Some(by.map_or(reply_by, |by| by.min(reply_by))),
            Self::Open | Self::Closing { .. } => by,
        }
    }

    /// A handle began this side's Close: the reply bound starts now.
    fn begin_close(&mut self, bounds: EndBounds) {
        if self.is_open() {
            *self = Self::Closing {
                reply_by: bounds.reply_by(),
                sent: false,
            };
        }
    }
}

/// The loop's ends of both channels, bound to the slot they report through.
/// Its one release path records the reason before either channel closes:
/// [`LoopChannels::settle`] at the loop's end, or dropping it when the loop
/// is dropped first, as when its runtime shuts down, which records
/// [`CloseReason::Dropped`] (or [`CloseReason::CloseUnanswered`], once this
/// side's Close has gone out). Recording keeps the first reason, so the drop after
/// a settle changes nothing.
pub(crate) struct LoopChannels {
    end_slot: Arc<EndSlot>,
    outgoing: mpsc::Receiver<TxChannelPayload>,
    inbound: mpsc::Sender<DataMessage>,
    phase: ClosePhase,
}

impl LoopChannels {
    pub(crate) fn new(
        end_slot: Arc<EndSlot>,
        outgoing: mpsc::Receiver<TxChannelPayload>,
        inbound: mpsc::Sender<DataMessage>,
    ) -> Self {
        Self {
            end_slot,
            outgoing,
            inbound,
            phase: ClosePhase::Open,
        }
    }

    /// Settle the end: record the reason, then answer the failed send and
    /// release the socket and both channels. A frame held under backpressure
    /// stays in the [`EndSlot`], for the receiver to take after the channel.
    fn settle(mut self, end: End, socket: (SocketSink, SocketStream)) {
        let reason = final_reason(end.reason, self.phase);
        self.end_slot.record(reason.clone(), &mut self.outgoing);
        if let Some(response_tx) = end.failed_send {
            let _ = response_tx.send(Err(reason.into()));
        }
        drop(socket);
    }
}

impl Drop for LoopChannels {
    fn drop(&mut self) {
        self.end_slot.record(
            final_reason(CloseReason::Dropped, self.phase),
            &mut self.outgoing,
        );
    }
}

/// Enqueue a frame and await the loop's result for this specific send.
pub(crate) async fn send_confirmed(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    message: Message,
) -> Result<(), SendRawError> {
    let (tx, rx) = oneshot::channel::<Result<(), SendRawError>>();
    match enqueue(sender, end_slot, message, Some(tx)).await? {
        Enqueued::Queued => confirmed(sender, end_slot, rx).await,
        Enqueued::CloseUnderWay => Err(SendRawError::Closing),
    }
}

/// The loop's result for a queued send.
async fn confirmed(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    rx: oneshot::Receiver<Result<(), SendRawError>>,
) -> Result<(), SendRawError> {
    if let Ok(result) = rx.await {
        return result;
    }
    // The loop let go of this send without answering: it ended, or its
    // runtime dropped it mid-send. Either way the outgoing channel closes in
    // the step that records the reason, so wait for that.
    Ok(ended(sender, end_slot).await?)
}

/// Wait for the connection to end, and return its reason.
async fn ended(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
) -> Result<(), CloseReason> {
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
) -> Result<(), SendRawError> {
    match enqueue(sender, end_slot, message, None).await? {
        Enqueued::Queued => Ok(()),
        Enqueued::CloseUnderWay => Err(SendRawError::Closing),
    }
}

/// What [`enqueue`] did with a frame it did not refuse.
enum Enqueued {
    Queued,
    /// A Close while this side's close is under way: nothing was queued.
    CloseUnderWay,
}

/// Queue a frame once there is room, and report what was done with it.
///
/// A Close begins this side's close under the slot's lock, before it waits
/// for room, so the reply bound covers the frames ahead of it and runs even
/// if it is cancelled. From then on a send is refused with
/// [`SendRawError::Closing`], at once or once it has room, never dropped by the
/// loop, and a Close queues nothing. Room comes first for the rest, so a send
/// cancelled while it waits has begun nothing. Once the reason is recorded,
/// every send returns it.
async fn enqueue(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    message: Message,
    response_tx: Option<oneshot::Sender<Result<(), SendRawError>>>,
) -> Result<Enqueued, SendRawError> {
    let close = is_close(&message);
    {
        let mut slot = end_slot.lock();
        if let Some(reason) = &slot.reason {
            return Err(reason.clone().into());
        }
        if slot.closing {
            return if close {
                Ok(Enqueued::CloseUnderWay)
            } else {
                Err(SendRawError::Closing)
            };
        }
        if close {
            slot.closing = true;
            end_slot.close_begun.notify_one();
        }
    }
    let permit = sender
        .reserve()
        .await
        .map_err(|_| end_slot.ended_reason())?;
    let slot = end_slot.lock();
    if let Some(reason) = &slot.reason {
        return Err(reason.clone().into());
    }
    if slot.closing && !close {
        return Err(SendRawError::Closing);
    }
    permit.send(TxChannelPayload {
        message,
        response_tx,
    });
    Ok(Enqueued::Queued)
}

/// The Close [`crate::Socketeer::close`] and [`crate::SocketeerTx::close`]
/// send.
pub(crate) fn normal_close() -> CloseFrame {
    CloseFrame {
        code: tungstenite::protocol::frame::coding::CloseCode::Normal,
        reason: Utf8Bytes::from_static("Closing Connection"),
    }
}

/// Send `frame` as this side's Close via the tx channel, or join the close
/// under way, and wait for the connection to end. A connection that ends
/// gracefully, by either side, counts as closed.
pub(crate) async fn send_close(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    frame: CloseFrame,
) -> Result<(), CloseReason> {
    let close = Message::Close(Some(frame));
    let result = match enqueue(sender, end_slot, close, None).await {
        // A Close is never refused with `Closing`: it joins the close.
        Ok(Enqueued::Queued | Enqueued::CloseUnderWay) | Err(SendRawError::Closing) => {
            ended(sender, end_slot).await
        }
        Err(SendRawError::Closed { reason }) => Err(reason),
    };
    match result {
        Err(reason) if reason.is_graceful() => Ok(()),
        result => result,
    }
}

/// The consumer's end of the inbound channel. Remembers whether its `Stream`
/// has reported the end, so the stream ends after one error.
#[derive(Debug)]
pub(crate) struct Inbound {
    channel: mpsc::Receiver<DataMessage>,
    reported: bool,
}

impl Inbound {
    pub(crate) fn new(channel: mpsc::Receiver<DataMessage>) -> Self {
        Self {
            channel,
            reported: false,
        }
    }

    /// Take and drop inbound frames, for a handle that will read no more,
    /// so a full buffer cannot hold back a Close queued behind it. Never
    /// resolves.
    pub(crate) async fn discard(&mut self) {
        while self.channel.recv().await.is_some() {}
        pending::<()>().await;
    }
}

/// Await the next inbound data frame, or the recorded reason once the channel
/// has closed. The async counterpart
/// to [`send_confirmed`]: both honor the same contract so the handle and its
/// split half share one receive path.
pub(crate) async fn recv_raw(
    inbound: &mut Inbound,
    end_slot: &EndSlot,
) -> Result<DataMessage, CloseReason> {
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
) -> Poll<Option<Result<DataMessage, RecvError>>> {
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

/// What the loop's timer calls for next.
enum Due {
    /// A keepalive is due.
    Keepalive,
    /// The peer stayed silent past the deadline.
    Expired,
    /// The peer left this side's Close unanswered past the reply bound.
    CloseUnanswered,
    /// An end read during a blocked write waited past the reply bound for
    /// the write to finish.
    EndStalled,
}

/// How long the peer has been silent, and so when it is owed a keepalive and
/// when it has been silent too long. Exists only while keepalives are on.
///
/// The peer is heard whenever the socket reads any bytes from it, so a frame
/// still arriving counts. The deadline is `timeout` after the answer to the
/// current silence fell due: when the keepalive that silence calls for went
/// out, or reading resumed after backpressure. A write in flight holds the
/// deadline still for as long as it is in flight.
#[derive(Debug)]
struct Liveness<'a> {
    keepalive: &'a Keepalive,
    /// When the socket last heard the peer.
    last_heard: &'a LastHeard,
    /// The last keepalive, which schedules the next.
    probed: Instant,
    /// When the answer to a silence fell due. It counts only for that
    /// silence.
    answer: Option<Answer>,
}

/// When the answer to the silence since `silence` fell due.
#[derive(Clone, Copy, Debug)]
struct Answer {
    silence: Instant,
    due: Instant,
}

impl<'a> Liveness<'a> {
    fn new(keepalive: &'a Keepalive, last_heard: &'a LastHeard) -> Self {
        Self {
            keepalive,
            last_heard,
            probed: Instant::now(),
            answer: None,
        }
    }

    /// The answer to the current silence, if it has fallen due.
    fn current_answer(&mut self) -> Option<&mut Answer> {
        let heard = self.last_heard.get();
        self.answer
            .as_mut()
            .filter(|answer| answer.silence == heard)
    }

    /// When inbound silence calls for a keepalive.
    fn owed(&self) -> Option<Instant> {
        later(self.last_heard.get(), self.keepalive.interval)
    }

    /// Whether the current silence is owed a keepalive by `now`.
    fn is_owed(&self, now: Instant) -> bool {
        self.owed().is_some_and(|owed| now >= owed)
    }

    /// The answer to the current silence falls due `now`.
    fn answer_falls_due(&mut self, now: Instant) {
        self.answer = Some(Answer {
            silence: self.last_heard.get(),
            due: now,
        });
    }

    /// When the next keepalive is due: one interval after the peer was last
    /// heard or probed.
    fn next_probe(&self) -> Option<Instant> {
        later(
            self.last_heard.get().max(self.probed),
            self.keepalive.interval,
        )
    }

    /// When the peer has been silent too long; `None` without a timeout,
    /// before the current silence's answer fell due, or when it would never
    /// come.
    fn expiry(&self) -> Option<Instant> {
        let heard = self.last_heard.get();
        let answer = self.answer.filter(|answer| answer.silence == heard)?;
        later(answer.due, self.keepalive.timeout?)
    }

    /// A keepalive is going out now. The first once the silence is owed one
    /// starts the deadline; later ones leave it where it is.
    fn probe_started(&mut self) {
        let now = Instant::now();
        self.probed = now;
        if self.is_owed(now) && self.current_answer().is_none() {
            self.answer_falls_due(now);
        }
    }

    /// Reading resumed after backpressure, during which no answer could be
    /// read: once one is owed, the peer gets a full timeout from now.
    fn reading_resumed(&mut self) {
        let now = Instant::now();
        if self.is_owed(now) {
            self.answer_falls_due(now);
        }
    }

    /// A write that waited for room in the send buffer from `waited_since`
    /// is no longer in flight: the deadline moves by the time it spent held.
    /// A write that never waited holds nothing.
    fn write_finished(&mut self, waited_since: Option<Instant>) {
        let now = Instant::now();
        if let Some(since) = waited_since
            && let Some(answer) = self.current_answer()
        {
            answer.due += now.saturating_duration_since(since.max(answer.due));
        }
    }

    /// Resolves when a keepalive falls due (with `probe`) or the deadline
    /// passes (with `watch`), whichever comes first; a keepalive wins a tie,
    /// so a loop that could not run on time probes before it expires. A
    /// keepalive whose time moved while waiting, because bytes of a frame
    /// still arriving were heard, waits for the new time.
    async fn due(&self, probe: bool, watch: bool) -> Due {
        loop {
            let next_probe = self.next_probe().filter(|_| probe);
            let expiry = self.expiry().filter(|_| watch);
            let (at, due) = match (next_probe, expiry) {
                (Some(next_probe), Some(expiry)) if expiry < next_probe => (expiry, Due::Expired),
                (Some(next_probe), _) => (next_probe, Due::Keepalive),
                (None, Some(expiry)) => (expiry, Due::Expired),
                (None, None) => return pending().await,
            };
            sleep_until(at).await;
            let moved = matches!(due, Due::Keepalive)
                && self.next_probe().is_none_or(|next| next > Instant::now());
            if !moved {
                return due;
            }
        }
    }
}

/// Whether a deadline `by` from now falls due (see [`later`]).
fn falls_due(by: Duration) -> bool {
    later(Instant::now(), by).is_some()
}

/// `at + by`, or `None` when that is too far ahead to sleep until, so it
/// never falls due. tokio's timer rounds a deadline up to the next
/// millisecond, which must also be representable.
fn later(at: Instant, by: Duration) -> Option<Instant> {
    let deadline = at.checked_add(by)?;
    deadline.checked_add(Duration::from_millis(1))?;
    Some(deadline)
}

/// What a connection's keepalive settles about how it ends, for the
/// handshake and the loop.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EndBounds {
    /// The keepalive interval and timeout the reply bound is taken from.
    interval: Option<Duration>,
    timeout: Option<Duration>,
    /// The bound the kernel puts on a write left unacknowledged, from the
    /// keepalive timeout ([`kernel_bound`]); its failure is the peer silent
    /// too long.
    pub(crate) kernel: Option<Duration>,
}

impl EndBounds {
    /// The kernel bound needs an interval that falls due: the timeout counts
    /// from a keepalive, so without one no peer is ended.
    pub(crate) fn of(keepalive: Option<&Keepalive>) -> Self {
        let interval = keepalive.map(|keepalive| keepalive.interval);
        let timeout = keepalive.and_then(|keepalive| keepalive.timeout);
        Self {
            interval,
            timeout,
            kernel: kernel_bound(timeout.filter(|_| interval.is_some_and(falls_due))),
        }
    }

    /// When a wait starting now for the peer's reply to this side's Close,
    /// or for the peer's own Close to be answered, must end (see
    /// [`CLOSE_REPLY_TIMEOUT`]). An interval or timeout too large to fall due
    /// from now counts as absent, so the wait is bounded whatever the
    /// keepalive and however long the connection has been open. Judged and
    /// added at the one instant, so the deadline always falls due: a
    /// duration handed to a timer that reads the clock again could not.
    pub(crate) fn reply_by(self) -> Option<Instant> {
        let now = Instant::now();
        later(now, self.reply_from(now))
    }

    /// How long a wait starting at `now` may last (see [`Self::reply_by`]).
    fn reply_from(self, now: Instant) -> Duration {
        let due = |&by: &Duration| later(now, by).is_some();
        match (self.interval.filter(due), self.timeout.filter(due)) {
            (_, Some(timeout)) => timeout,
            (Some(interval), None) => interval.max(CLOSE_REPLY_TIMEOUT),
            (None, None) => CLOSE_REPLY_TIMEOUT,
        }
    }

    /// Why a socket failure ends the connection, on every path that sends
    /// or reads. With a keepalive timeout, where the kernel bounds
    /// unacknowledged writes (`TCP_USER_TIMEOUT` on Linux), its time-out is
    /// the peer silent too long.
    pub(crate) fn socket_failed(self, e: tungstenite::Error) -> CloseReason {
        match &e {
            tungstenite::Error::Io(io)
                if self.kernel.is_some() && io.kind() == ErrorKind::TimedOut =>
            {
                deadline_passed()
            }
            _ => CloseReason::Socket(Arc::new(e)),
        }
    }
}

/// Whether the loop reads the socket.
enum Mode {
    /// Reading.
    Reading,
    /// A frame waits in the [`EndSlot`] for room in the receive buffer, so
    /// reading stops and the deadline is suspended.
    Holding,
    /// The connection's end was read during a blocked socket write; the loop
    /// handles it once the write is done, or ends for it at `by`.
    Ending { ending: Ending, by: Option<Instant> },
}

/// An inbound item: data for the consumer, a control frame the loop has
/// nothing to do for, or the connection's end. The one classification the
/// socket loop and [`crate::HandshakeContext`] share.
pub(crate) enum Item {
    Data(DataMessage),
    Control,
    End(Ending),
}

impl Item {
    pub(crate) fn of(item: InboundItem) -> Self {
        match item {
            Some(Ok(Message::Close(frame))) => Self::End(Ending::Close(frame)),
            Some(Ok(message)) => DataMessage::try_from(message).map_or(Self::Control, Self::Data),
            Some(Err(e)) => Self::End(Ending::Failed(e)),
            None => Self::End(Ending::Closed),
        }
    }
}

/// An inbound item that ends the connection.
pub(crate) enum Ending {
    /// The peer's Close.
    Close(Option<CloseFrame>),
    /// A read error.
    Failed(tungstenite::Error),
    /// The end of the stream.
    Closed,
}

impl Ending {
    /// Why it ends the connection. Once this side's Close has gone out,
    /// [`final_reason`] makes the peer's Close [`CloseReason::Local`] and
    /// anything else [`CloseReason::CloseUnanswered`].
    pub(crate) fn reason(self, bounds: EndBounds) -> CloseReason {
        match self {
            Self::Close(frame) => CloseReason::Peer { frame },
            Self::Failed(e) => bounds.socket_failed(e),
            Self::Closed => CloseReason::Peer { frame: None },
        }
    }

    /// Why it ends the connection, once the peer's Close is answered within
    /// the reply bound, and no later than a close this side began, so a peer
    /// that stops reading cannot hold the end back.
    async fn finish(
        self,
        sink: &mut SocketSink,
        bounds: EndBounds,
        phase: ClosePhase,
    ) -> CloseReason {
        if self.is_close() {
            answer_close(sink, phase.no_later_than_reply(bounds.reply_by())).await;
        }
        self.reason(bounds)
    }

    /// Whether it is the peer's Close, which is owed an answer.
    pub(crate) fn is_close(&self) -> bool {
        matches!(self, Self::Close(_))
    }
}

/// Answer the peer's Close, giving up at `by`.
pub(crate) async fn answer_close(sink: &mut SocketSink, by: Option<Instant>) {
    #[cfg_attr(not(feature = "tracing"), allow(unused_variables))]
    match until(by, sink.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            #[cfg(feature = "tracing")]
            error!("Error answering the peer's Close: {:?}", e);
        }
        Err(_) => {
            #[cfg(feature = "tracing")]
            error!("The peer did not take the answer to its Close in time");
        }
    }
}

/// `work`'s output, or [`Elapsed`] once `by` passes first; with no `by`,
/// which [`later`] gives only for a deadline that never falls due, it waits.
pub(crate) async fn until<F: Future>(by: Option<Instant>, work: F) -> Result<F::Output, Elapsed> {
    match by {
        Some(by) => timeout_at(by, work).await,
        None => Ok(work.await),
    }
}

/// The loop's view of the inbound side: the socket's read half, the
/// consumer's channel, whether the loop reads, and the peer's liveness.
struct Reader<'a> {
    stream: &'a mut SocketStream,
    sender: &'a mpsc::Sender<DataMessage>,
    end_slot: &'a EndSlot,
    /// `None` without keepalives.
    liveness: Option<Liveness<'a>>,
    mode: Mode,
    bounds: EndBounds,
}

impl Reader<'_> {
    /// The ending read during a blocked write, if there is one; reading
    /// resumes.
    fn take_ending(&mut self) -> Option<Ending> {
        match std::mem::replace(&mut self.mode, Mode::Reading) {
            Mode::Ending { ending, .. } => Some(ending),
            mode => {
                self.mode = mode;
                None
            }
        }
    }

    /// When an ending read during a blocked write ends the connection.
    fn ending_by(&self) -> Option<Instant> {
        match self.mode {
            Mode::Ending { by, .. } => by,
            _ => None,
        }
    }

    /// The deadline fired. A frame that arrived while the loop was not
    /// scheduled is the answer, even if the deadline became ready with it.
    /// If the peer was heard since the deadline was set, by bytes read
    /// earlier or by the read just tried (a frame still arriving), it moved,
    /// and there is nothing to do. Otherwise the peer is presumed dead. The
    /// read ignores the task's budget, which the deadline firing may have
    /// spent, so it sees a frame that is waiting.
    fn answer_at_deadline(&mut self) -> Result<Option<InboundItem>, CloseReason> {
        if let Some(incoming) = coop::unconstrained(self.stream.next()).now_or_never() {
            return Ok(Some(incoming));
        }
        let expired = self
            .liveness
            .as_ref()
            .and_then(Liveness::expiry)
            .is_some_and(|expiry| expiry <= Instant::now());
        if expired {
            Err(deadline_passed())
        } else {
            Ok(None)
        }
    }

    /// Hand a data frame to the consumer, or hold it in the [`EndSlot`] while
    /// the receive buffer is full.
    fn deliver(&mut self, frame: DataMessage, phase: ClosePhase) -> LoopState {
        match self.sender.try_send(frame) {
            Ok(()) => LoopState::Running,
            Err(TrySendError::Closed(_)) => consumer_gone(phase, self.end_slot),
            Err(TrySendError::Full(frame)) => {
                #[cfg(feature = "tracing")]
                trace!("Receive buffer full; holding frame and applying backpressure");
                *self.end_slot.held() = Some(frame);
                self.mode = Mode::Holding;
                LoopState::Running
            }
        }
    }

    /// The receive buffer has room: deliver the held frame, and give the peer
    /// a full timeout from now, since no answer could be read meanwhile.
    fn room(
        &mut self,
        permit: Result<mpsc::Permit<'_, DataMessage>, ChannelClosed<()>>,
        phase: ClosePhase,
    ) -> LoopState {
        self.mode = Mode::Reading;
        let Ok(permit) = permit else {
            self.end_slot.held().take();
            return consumer_gone(phase, self.end_slot);
        };
        if let Some(frame) = self.end_slot.held().take() {
            permit.send(frame);
        }
        if let Some(liveness) = &mut self.liveness {
            liveness.reading_resumed();
        }
        LoopState::Running
    }

    /// Handle an item read from the socket: deliver data, or end the
    /// connection, answering the peer's Close within the reply bound. During
    /// a blocked write an ending waits for the write, or for the reply bound,
    /// no later than the close's own.
    /// tungstenite answers a Ping itself, with a Pong echoing it, on the next
    /// read or write.
    async fn inbound(
        &mut self,
        incoming: InboundItem,
        sink: &mut SocketSink,
        writing: bool,
        phase: ClosePhase,
    ) -> LoopState {
        match Item::of(incoming) {
            Item::Data(frame) => self.deliver(frame, phase),
            Item::Control => LoopState::Running,
            Item::End(ending) if writing => {
                self.mode = Mode::Ending {
                    ending,
                    by: phase.no_later_than_reply(self.bounds.reply_by()),
                };
                LoopState::Running
            }
            Item::End(ending) => LoopState::ended(ending.finish(sink, self.bounds, phase).await),
        }
    }
}

/// The consumer stopped taking inbound frames. After this side's Close the
/// frame is dropped and the loop reads on for the reply; before it, the
/// handles were dropped without closing.
fn consumer_gone(phase: ClosePhase, end_slot: &EndSlot) -> LoopState {
    if end_slot.abandoned(phase) {
        LoopState::ended(CloseReason::Dropped)
    } else {
        LoopState::Running
    }
}

/// A write in flight: its frames not yet handed to the sink, and what to do
/// once they are flushed.
struct Write {
    frames: VecDeque<Message>,
    response_tx: Option<oneshot::Sender<Result<(), SendRawError>>>,
    close: bool,
    /// When the sink first had no room for it, if it has waited.
    waited_since: Option<Instant>,
}

impl Write {
    fn new(
        frames: impl IntoIterator<Item = Message>,
        response_tx: Option<oneshot::Sender<Result<(), SendRawError>>>,
    ) -> Self {
        let frames: VecDeque<Message> = frames.into_iter().map(close_message).collect();
        let close = frames.iter().any(is_close);
        Self {
            frames,
            response_tx,
            close,
            waited_since: None,
        }
    }
}

/// Drive the write in flight: hand its frames to the sink as it has room,
/// then flush. Resolves with the finished write; never while none is in
/// flight. Cancel-safe: a frame leaves `frames` only as the sink takes it.
/// A Close goes to the sink only once a flush has sent any Pong tungstenite
/// owes for a Ping already read, since it would put that Pong after the
/// Close.
async fn drive(
    sink: &mut SocketSink,
    writing: &mut Option<Write>,
) -> (Write, Result<(), tungstenite::Error>) {
    let Some(write) = writing.as_mut() else {
        return pending().await;
    };
    let result = poll_fn(|cx| {
        let poll = push(sink, &mut write.frames, cx);
        if poll.is_pending() {
            write.waited_since.get_or_insert_with(Instant::now);
        }
        poll
    })
    .await;
    match writing.take() {
        Some(write) => (write, result),
        None => pending().await,
    }
}

/// Hand `frames` to the sink as it has room, then flush.
fn push(
    sink: &mut SocketSink,
    frames: &mut VecDeque<Message>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), tungstenite::Error>> {
    while !frames.is_empty() {
        ready!(sink.poll_ready_unpin(cx))?;
        if frames.front().is_some_and(is_close) {
            ready!(sink.poll_flush_unpin(cx))?;
        }
        if let Some(frame) = frames.pop_front() {
            sink.start_send_unpin(frame)?;
        }
    }
    sink.poll_flush_unpin(cx)
}

/// Resolves at the first of `at`, or when the peer's silence calls for
/// something, as [`Liveness::due`] says.
async fn next_due(
    liveness: Option<&Liveness<'_>>,
    at: Option<(Instant, Due)>,
    probe: bool,
    watch: bool,
) -> Due {
    let fixed = async {
        match at {
            Some((at, due)) => {
                sleep_until(at).await;
                due
            }
            None => pending().await,
        }
    };
    let silence = async {
        match liveness {
            Some(liveness) => liveness.due(probe, watch).await,
            None => pending().await,
        }
    };
    select! {
        biased;
        due = fixed => due,
        due = silence => due,
    }
}

/// Run the connection until it ends, then settle the end.
///
/// One `select!` drives everything: the write in flight, if any, the
/// socket's read half, the outgoing channel (while nothing is in flight),
/// room in the receive buffer, and the timer.
///
/// An inbound data frame goes straight to the consumer when the receive
/// buffer has room. When it is full, the loop holds that one frame in the
/// [`EndSlot`] and stops reading the socket until there is room, while still
/// sending outgoing frames and keepalives: unread bytes stay in the TCP
/// buffer (end-to-end backpressure), memory is bounded to the one frame, and
/// it is delivered before the next is read. Held in the [`EndSlot`], the frame
/// survives the loop being dropped; if the connection ends meanwhile, it
/// stays there for the receiver to take once the channel has drained. The
/// keepalive timeout is suspended while a frame is held, since no answer can
/// be read, and starts over once it is delivered.
///
/// A write in flight (the send buffer is full) keeps the loop reading, and
/// holds the keepalive deadline still; on Linux the kernel bounds a write
/// the peer takes none of (`TCP_USER_TIMEOUT`, set at connect), whether the
/// link is dead or the peer's receive window stays shut.
#[cfg_attr(feature = "tracing", instrument(skip(channels, keepalive)))]
pub(crate) async fn socket_loop_split(
    mut channels: LoopChannels,
    mut sink: SocketSink,
    mut stream: SocketStream,
    keepalive: Option<Keepalive>,
    bounds: EndBounds,
    last_heard: Arc<LastHeard>,
) {
    let mut reader = Reader {
        stream: &mut stream,
        sender: &channels.inbound,
        end_slot: &channels.end_slot,
        liveness: keepalive
            .as_ref()
            .map(|keepalive| Liveness::new(keepalive, &last_heard)),
        mode: Mode::Reading,
        bounds,
    };
    let outgoing = &mut channels.outgoing;
    let phase = &mut channels.phase;
    let mut writing: Option<Write> = None;
    // Frames taken from the outgoing channel during a write once this side's
    // close has begun, to go out in order after it. Taking them is how the
    // loop learns every send handle is gone while a write blocks.
    let mut backlog = VecDeque::new();
    // Every send handle is gone after this side's Close, so nothing more can
    // go out: the loop only waits for the peer's reply.
    let mut senders_gone = false;
    // Built once, not per pass: it fires at most once, and the phase then
    // leaves `Open`. Its own handle on the slot, so `channels` can settle.
    let end_slot = Arc::clone(&channels.end_slot);
    let mut close_begun = std::pin::pin!(end_slot.close_begun.notified());
    let mut end = loop {
        let state = if writing.is_none()
            && let Some(ending) = reader.take_ending()
        {
            LoopState::ended(ending.finish(&mut sink, bounds, *phase).await)
        } else if writing.is_none()
            && let Some(payload) = backlog.pop_front()
        {
            take_outgoing(
                Some(payload),
                phase,
                bounds,
                &mut writing,
                &mut backlog,
                &mut senders_gone,
                reader.end_slot,
            )
        } else {
            let in_flight = writing.is_some();
            let holding = matches!(reader.mode, Mode::Holding);
            let reading = matches!(reader.mode, Mode::Reading);
            let fixed = match (*phase, reader.ending_by()) {
                (_, Some(by)) => Some((by, Due::EndStalled)),
                (ClosePhase::Closing { reply_by, .. }, None) => {
                    reply_by.map(|at| (at, Due::CloseUnanswered))
                }
                (ClosePhase::Open, None) => None,
            };
            let liveness = reader.liveness.as_ref().filter(|_| phase.is_open());
            select! {
                (write, result) = drive(&mut sink, &mut writing) => {
                    finish_write(write, result, &mut sink, &mut reader, phase).await
                },
                payload = outgoing.recv(), if !senders_gone && (!in_flight || !phase.is_open()) => {
                    take_outgoing(payload, phase, bounds, &mut writing, &mut backlog, &mut senders_gone, reader.end_slot)
                },
                () = &mut close_begun, if phase.is_open() => {
                    phase.begin_close(bounds);
                    LoopState::Running
                },
                // Every handle is gone after this side's Close: no one is left
                // to see the reply, so stop waiting for it.
                () = reader.sender.closed(), if senders_gone => LoopState::ended(phase.unanswered()),
                incoming = reader.stream.next(), if reading => {
                    reader.inbound(incoming, &mut sink, in_flight, *phase).await
                },
                permit = reader.sender.reserve(), if holding => reader.room(permit, *phase),
                due = next_due(liveness, fixed, !in_flight, !in_flight && !holding) => match due {
                    Due::Keepalive => {
                        if let Some(liveness) = reader.liveness.as_mut() {
                            liveness.probe_started();
                            writing = Some(Write::new(keepalive_frames(liveness.keepalive), None));
                        }
                        LoopState::Running
                    }
                    Due::Expired => match reader.answer_at_deadline() {
                        Ok(Some(incoming)) => {
                            reader.inbound(incoming, &mut sink, false, *phase).await
                        }
                        Ok(None) => LoopState::Running,
                        Err(reason) => LoopState::ended(reason),
                    },
                    // It ends the close this side began, even under
                    // backpressure or behind a blocked write: a consumer that
                    // never makes room, or a peer that never reads, would
                    // otherwise park the loop for good.
                    Due::CloseUnanswered => LoopState::ended(phase.unanswered()),
                    Due::EndStalled => LoopState::ended(
                        reader
                            .take_ending()
                            .map_or(CloseReason::Dropped, |ending| ending.reason(reader.bounds)),
                    ),
                },
            }
        };
        if let LoopState::Ended(end) = state {
            break end;
        }
    };
    // A write the end cut short is answered with the end.
    if let Some(write) = writing.take()
        && end.failed_send.is_none()
    {
        end.failed_send = write.response_tx;
    }
    channels.settle(end, (sink, stream));
}

/// Start writing a frame taken from the outgoing channel, or, during a
/// write, queue it in `backlog` to go out after it. A Close begins this
/// side's close, if no handle has begun it yet. After this side's Close has
/// gone out nothing more is sent. With no frame every send handle is gone:
/// before this side's close that abandons the connection, and once it has
/// begun the loop only waits for the reply.
fn take_outgoing(
    payload: Option<TxChannelPayload>,
    phase: &mut ClosePhase,
    bounds: EndBounds,
    writing: &mut Option<Write>,
    backlog: &mut VecDeque<TxChannelPayload>,
    senders_gone: &mut bool,
    end_slot: &EndSlot,
) -> LoopState {
    match payload {
        Some(payload) if writing.is_some() => backlog.push_back(payload),
        Some(payload) if !phase.sent() => {
            let write = Write::new([payload.message], payload.response_tx);
            if write.close {
                phase.begin_close(bounds);
            }
            *writing = Some(write);
        }
        // Unreachable through the handles, which refuse a send after the
        // Close under the slot's lock.
        Some(refused) => {
            if let Some(response_tx) = refused.response_tx {
                let _ = response_tx.send(Err(SendRawError::Closing));
            }
        }
        None if end_slot.abandoned(*phase) => {
            #[cfg(feature = "tracing")]
            error!("Socketeer dropped without closing connection");
            return LoopState::ended(CloseReason::Dropped);
        }
        None => {
            phase.begin_close(bounds);
            *senders_gone = true;
        }
    }
    LoopState::Running
}

/// The state a finished write leaves. A Close that went out moves the close
/// to sent. A write that failed after an ending was read ends the connection
/// for the ending's reason, since it was read first, answering the peer's
/// Close as any ending does (tungstenite refuses the write once it has read
/// that Close); the failed send still learns that reason.
async fn finish_write(
    write: Write,
    result: Result<(), tungstenite::Error>,
    sink: &mut SocketSink,
    reader: &mut Reader<'_>,
    phase: &mut ClosePhase,
) -> LoopState {
    if let Some(liveness) = &mut reader.liveness {
        liveness.write_finished(write.waited_since);
    }
    match result {
        Ok(()) => {
            if write.close
                && let ClosePhase::Closing { sent, .. } = phase
            {
                *sent = true;
            }
            // A caller that stopped waiting for the result (a cancelled
            // send) has not dropped its handle, so the connection carries on.
            if let Some(response_tx) = write.response_tx {
                let _ = response_tx.send(Ok(()));
            }
            LoopState::Running
        }
        Err(e) => {
            #[cfg(feature = "tracing")]
            error!("Error sending: {:?}", e);
            let reason = match reader.take_ending() {
                Some(ending) => ending.finish(sink, reader.bounds, *phase).await,
                None => reader.bounds.socket_failed(e),
            };
            LoopState::Ended(End {
                reason,
                failed_send: write.response_tx,
            })
        }
    }
}

/// A Close built as a raw frame, as a [`Message::Close`], so tungstenite
/// knows this side has closed and sends nothing after it: no Pong, and no
/// second Close to answer the peer's. A payload too short for a code carries
/// none, and a reason that is not UTF-8 is replaced lossily.
pub(crate) fn close_message(message: Message) -> Message {
    match message {
        Message::Frame(frame) if frame.header().opcode == OpCode::Control(Control::Close) => {
            let payload = frame.into_payload();
            Message::Close(
                payload
                    .split_first_chunk()
                    .map(|(code, reason)| CloseFrame {
                        code: u16::from_be_bytes(*code).into(),
                        reason: String::from_utf8_lossy(reason).into_owned().into(),
                    }),
            )
        }
        message => message,
    }
}

/// Whether `message` is a Close, including one built as a raw close frame.
pub(crate) fn is_close(message: &Message) -> bool {
    match message {
        Message::Close(_) => true,
        Message::Frame(frame) => frame.header().opcode == OpCode::Control(Control::Close),
        _ => false,
    }
}

/// A close whose Close went out ends [`CloseReason::Local`] when the peer
/// answers, and unanswered however else the wait for the reply ended. Before
/// its Close goes out, whatever ends the connection first is the reason.
fn final_reason(reason: CloseReason, phase: ClosePhase) -> CloseReason {
    match reason {
        CloseReason::Peer { frame } if phase.sent() => CloseReason::Local { reply: frame },
        _ if phase.sent() => phase.unanswered(),
        reason => reason,
    }
}

/// What the inbound stream yields.
pub(crate) type InboundItem = Option<Result<Message, tungstenite::Error>>;

/// A peer silent past the deadline is presumed dead. Only an open
/// connection has that deadline: after this side's Close, its reply deadline
/// bounds the wait instead.
fn deadline_passed() -> CloseReason {
    #[cfg(feature = "tracing")]
    error!("No frame from peer within the keepalive timeout");
    CloseReason::KeepaliveTimeout
}

/// The keepalive's frames. With a timeout, a custom message goes with an
/// empty Ping, which every peer must answer, so a peer that ignores the
/// custom message is not taken for a dead one.
fn keepalive_frames(keepalive: &Keepalive) -> Vec<Message> {
    #[cfg(feature = "tracing")]
    trace!("No frame from the peer for an interval; sending a keepalive");
    let message = keepalive.message.to_message();
    if keepalive.timeout.is_some() && keepalive.message != KeepaliveMessage::Ping {
        vec![message, KeepaliveMessage::Ping.to_message()]
    } else {
        vec![message]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    /// The largest `Duration` that can be added to `at` without overflowing.
    fn headroom(at: std::time::Instant) -> Duration {
        let (mut lo, mut hi) = (Duration::ZERO, Duration::MAX);
        while lo < hi {
            let mid = hi.saturating_sub(hi.abs_diff(lo) / 2);
            if at.checked_add(mid).is_some() {
                lo = mid;
            } else {
                hi = mid.saturating_sub(Duration::from_nanos(1));
            }
        }
        lo
    }

    /// Spec 2 and `CLOSE_REPLY_TIMEOUT`: a close's reply bound is always
    /// reached, even for a close begun as the timeout stops falling due.
    #[test]
    fn a_close_begun_as_the_timeout_stops_falling_due_is_bounded() {
        const TRIALS: usize = 2000;
        let mut unbounded = 0;
        for _ in 0..TRIALS {
            // The timeout stops falling due 20 microseconds from now.
            let edge = std::time::Instant::now() + Duration::from_micros(20);
            let timeout = headroom(edge)
                .checked_sub(Duration::from_millis(1))
                .unwrap();
            let keepalive = Keepalive::every(Duration::from_secs(1)).timeout(timeout);
            let bounds = EndBounds::of(Some(&keepalive));
            // Begin closes until the edge has passed, as the loop does.
            loop {
                let mut phase = ClosePhase::Open;
                phase.begin_close(bounds);
                if let ClosePhase::Closing { reply_by: None, .. } = phase {
                    unbounded += 1;
                    break;
                }
                if std::time::Instant::now() > edge + Duration::from_micros(20) {
                    break;
                }
            }
        }
        assert_eq!(
            unbounded, 0,
            "{unbounded} of {TRIALS} closes begun at the edge had no reply bound"
        );
    }

    /// Spec 2 and `CLOSE_REPLY_TIMEOUT`: a reply wait begun as the timeout
    /// stops falling due, as the handshake and the loop's answer to a peer's
    /// Close begin one, neither panics in the timer nor goes unbounded.
    #[test]
    fn a_reply_wait_begun_as_the_timeout_stops_falling_due_is_bounded() {
        const TRIALS: usize = 200;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let (mut panicked, mut unbounded) = (0, 0);
        for _ in 0..TRIALS {
            // The timeout stops falling due 20 microseconds from now.
            let edge = std::time::Instant::now() + Duration::from_micros(20);
            let timeout = headroom(edge)
                .checked_sub(Duration::from_millis(1))
                .unwrap();
            let keepalive = Keepalive::every(Duration::from_secs(1)).timeout(timeout);
            let bounds = EndBounds::of(Some(&keepalive));
            // Begin waits until the edge has passed.
            loop {
                let by = bounds.reply_by();
                if by.is_none() {
                    unbounded += 1;
                    break;
                }
                let waited = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    runtime.block_on(async {
                        let wait = std::pin::pin!(until(by, pending::<()>()));
                        let _ = futures::poll!(wait);
                    });
                }));
                if waited.is_err() {
                    panicked += 1;
                    break;
                }
                if std::time::Instant::now() > edge + Duration::from_micros(20) {
                    break;
                }
            }
        }
        assert_eq!(
            (panicked, unbounded),
            (0, 0),
            "of {TRIALS} reply waits begun at the edge, {panicked} panicked and {unbounded} had no bound"
        );
    }

    /// `Keepalive::timeout`: with an interval that never falls due, no peer
    /// is ended, so the kernel gets no bound either (it matters on Linux).
    #[test]
    fn no_kernel_bound_when_the_interval_never_falls_due() {
        let keepalive = Keepalive::every(Duration::MAX).timeout(Duration::from_secs(1));
        assert_eq!(EndBounds::of(Some(&keepalive)).kernel, None);
    }

    /// Stand in for a socket loop that records `reason` and exits while a
    /// payload is still queued in its tx channel, dropping it unanswered.
    async fn exit_with_queued_payload(
        mut receiver: mpsc::Receiver<TxChannelPayload>,
        end_slot: Arc<EndSlot>,
        reason: CloseReason,
    ) {
        while receiver.is_empty() {
            tokio::task::yield_now().await;
        }
        end_slot.record(reason, &mut receiver);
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
        assert!(matches!(
            result,
            Err(SendRawError::Closed {
                reason: CloseReason::Dropped
            })
        ));
    }

    /// A raw Close is a plain send: a graceful end while it is queued is
    /// still the end, as it is once the channel has closed.
    #[tokio::test]
    async fn a_raw_close_begun_at_a_graceful_end_reports_the_end() {
        let (sender, receiver) = mpsc::channel(4);
        let end_slot = Arc::<EndSlot>::default();
        let exited = tokio::spawn(exit_with_queued_payload(
            receiver,
            Arc::clone(&end_slot),
            CloseReason::Local { reply: None },
        ));
        let result = send_confirmed(&sender, &end_slot, Message::Close(None)).await;
        exited.await.unwrap();
        assert!(matches!(
            result,
            Err(SendRawError::Closed {
                reason: CloseReason::Local { .. }
            })
        ));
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
        let result = send_close(&sender, &end_slot, normal_close()).await;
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
            CloseReason::KeepaliveTimeout,
        ));
        let result = send_close(&sender, &end_slot, normal_close()).await;
        exited.await.unwrap();
        assert!(matches!(result, Err(CloseReason::KeepaliveTimeout)));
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
        assert!(CloseReason::KeepaliveTimeout.source().is_none());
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
        let codec = Error::Decode(crate::DecodeError::Custom("bad payload".into()));
        assert_eq!(codec.to_string(), "failed to decode a message");
        assert_eq!(
            std::error::Error::source(&codec)
                .map(ToString::to_string)
                .as_deref(),
            Some("bad payload")
        );
    }

    #[test]
    fn only_a_close_by_either_side_is_graceful() {
        assert!(CloseReason::Local { reply: None }.is_graceful());
        assert!(CloseReason::Peer { frame: None }.is_graceful());
        assert!(!CloseReason::KeepaliveTimeout.is_graceful());
        assert!(!CloseReason::Dropped.is_graceful());
        for sent in [true, false] {
            assert!(!CloseReason::CloseUnanswered { sent }.is_graceful());
        }
    }

    #[test]
    fn every_caller_sees_the_reason() {
        for reason in [CloseReason::KeepaliveTimeout, CloseReason::Dropped] {
            let slot = EndSlot::default();
            let (_sender, mut outgoing) = mpsc::channel(1);
            slot.record(reason, &mut outgoing);
            let first = slot.ended_reason().to_string();
            for _ in 0..3 {
                assert_eq!(slot.ended_reason().to_string(), first);
            }
        }
    }

    /// Contract 4: a frame already waiting when the deadline fires is the
    /// answer. Here the deadline's sleep took the task's last unit of tokio's
    /// cooperative budget (as `Liveness::due`'s `sleep_until` does when it
    /// fires), so the probe for a waiting frame is refused by the budget,
    /// not by an empty socket.
    async fn answer_at_deadline_with_budget(exhaust: bool) -> &'static str {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (send_now, sent) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            sent.await.unwrap();
            ws.send(Message::text("late answer")).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let (socket, _, last_heard) = crate::stamped::connect(format!("ws://{address}"), None)
            .await
            .unwrap();
        let (_sink, mut stream) = socket.split();
        let keepalive =
            Keepalive::every(Duration::from_millis(10)).timeout(Duration::from_millis(10));
        let (inbound, _inbound_rx) = mpsc::channel(4);
        let end_slot = EndSlot::default();
        let mut reader = Reader {
            stream: &mut stream,
            sender: &inbound,
            end_slot: &end_slot,
            liveness: Some(Liveness::new(&keepalive, &last_heard)),
            mode: Mode::Reading,
            bounds: EndBounds::of(Some(&keepalive)),
        };
        // Silent past interval + timeout, then the answer lands just before
        // the deadline is checked.
        tokio::time::sleep(Duration::from_millis(40)).await;
        send_now.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        if exhaust {
            // Spend the budget down to nothing without yielding, as a loop
            // whose `sleep_until` took the last unit has.
            while coop::has_budget_remaining() {
                coop::consume_budget().await;
            }
        }
        let outcome = match reader.answer_at_deadline() {
            Ok(Some(Some(Ok(Message::Text(_))))) => "answer",
            Ok(Some(_)) => "other item",
            Ok(None) => "moved",
            Err(CloseReason::KeepaliveTimeout) => "KeepaliveTimeout",
            Err(_) => "other reason",
        };
        server.abort();
        outcome
    }

    #[tokio::test]
    async fn a_waiting_frame_answers_the_deadline() {
        assert_eq!(answer_at_deadline_with_budget(false).await, "answer");
    }

    #[tokio::test]
    async fn a_waiting_frame_answers_the_deadline_on_the_last_budget_unit() {
        assert_eq!(answer_at_deadline_with_budget(true).await, "answer");
    }

    #[test]
    fn the_first_recorded_reason_stays() {
        let slot = EndSlot::default();
        slot.record(CloseReason::Local { reply: None }, &mut mpsc::channel(1).1);
        slot.record(failed(), &mut mpsc::channel(1).1);
        assert!(matches!(slot.reason(), Some(CloseReason::Local { .. })));
    }

    /// A socket time-out with a keepalive timeout set is the keepalive
    /// timeout only where the kernel bounds unacknowledged writes.
    #[test]
    fn a_socket_time_out_is_a_keepalive_timeout_only_under_the_kernel_bound() {
        let keepalive = Keepalive::every(Duration::from_secs(1)).timeout(Duration::from_secs(1));
        let timed_out = tungstenite::Error::Io(std::io::ErrorKind::TimedOut.into());
        let reason = EndBounds::of(Some(&keepalive)).socket_failed(timed_out);
        if cfg!(target_os = "linux") {
            assert!(
                matches!(reason, CloseReason::KeepaliveTimeout),
                "got {reason:?}"
            );
        } else {
            assert!(matches!(reason, CloseReason::Socket(_)), "got {reason:?}");
        }
    }
}
