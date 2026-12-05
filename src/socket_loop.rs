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
use std::future::pending;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::{
    select,
    sync::{
        mpsc,
        mpsc::error::{SendError, TrySendError},
        oneshot,
    },
    task::coop,
    time::{Instant, sleep_until},
};
use tokio_tungstenite::tungstenite::{
    self, Message, Utf8Bytes,
    protocol::{
        CloseFrame,
        frame::coding::{Control, OpCode},
    },
};

#[cfg(feature = "tracing")]
use tracing::{error, info, instrument, trace};

use crate::stamped::{ClientSocket, LastHeard};
use crate::{CloseReason, Error, Keepalive, KeepaliveMessage};

/// A frame to send, paired with a one-shot the loop uses to report the result
/// of the underlying `sink.send`. `None` for fire-and-forget sends.
#[derive(Debug)]
pub(crate) struct TxChannelPayload {
    pub(crate) message: Message,
    pub(crate) response_tx: Option<oneshot::Sender<Result<(), CloseReason>>>,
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
    state: Mutex<SlotState>,
    held: Mutex<Option<Message>>,
}

/// What the [`EndSlot`]'s one lock guards, so a send checks both at once.
#[derive(Debug, Default)]
struct SlotState {
    /// Why the connection ended, once the loop has recorded it.
    reason: Option<CloseReason>,
    /// A handle has begun this side's close, so nothing more may be sent.
    closing: bool,
}

impl EndSlot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
            slot.reason.get_or_insert(reason);
            outgoing.close();
        }
        drop(outgoing);
    }

    /// Why the connection ended, once the loop has recorded it.
    pub(crate) fn reason(&self) -> Option<CloseReason> {
        self.lock().reason.clone()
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
    if !enqueue(sender, end_slot, message, Some(tx)).await? {
        return Ok(());
    }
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
    enqueue(sender, end_slot, message, None).await.map(drop)
}

/// Queue a frame once there is room, and report whether it was queued.
///
/// Room comes first, so a send cancelled while it waits has begun nothing.
/// The frame is then queued under the slot's lock, so the channel's order and
/// this side's close agree: a frame ahead of the Close goes out, and one after
/// it is refused here with [`CloseReason::Local`], never dropped by the loop.
/// A Close begins this side's close; one while a close is already under way
/// queues nothing. Once the reason is recorded, every send returns it.
async fn enqueue(
    sender: &mpsc::Sender<TxChannelPayload>,
    end_slot: &EndSlot,
    message: Message,
    response_tx: Option<oneshot::Sender<Result<(), CloseReason>>>,
) -> Result<bool, CloseReason> {
    let permit = sender
        .reserve()
        .await
        .map_err(|_| end_slot.ended_reason())?;
    let mut slot = end_slot.lock();
    if let Some(reason) = &slot.reason {
        return Err(reason.clone());
    }
    let close = is_close(&message);
    if slot.closing {
        return if close {
            Ok(false)
        } else {
            Err(CloseReason::Local)
        };
    }
    slot.closing = close;
    permit.send(TxChannelPayload {
        message,
        response_tx,
    });
    Ok(true)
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

/// What the peer's silence calls for next.
enum Due {
    /// A keepalive is due.
    Keepalive,
    /// The peer stayed silent past the deadline.
    Expired,
}

/// How long the peer has been silent, and so when it is owed a keepalive and
/// when it has been silent too long. Exists only while keepalives are on.
///
/// The peer is heard whenever the socket reads anything from it, so a frame
/// still arriving counts, or the peer takes bytes of a blocked write (see
/// [`Keepalive`]'s "Hearing the peer" for what that cannot see). The deadline
/// is `timeout` after the answer to the current silence fell due: when the
/// keepalive that silence calls for went out, one interval after the peer was
/// last heard.
#[derive(Debug)]
struct Liveness<'a> {
    keepalive: &'a Keepalive,
    /// When the socket last heard the peer.
    last_heard: &'a LastHeard,
    /// The last inbound frame, or when the loop started.
    frame_heard: Instant,
    /// The last keepalive, which schedules the next.
    probed: Instant,
    /// When the answer to a silence fell due: its keepalive went out, a
    /// write that kept it from going out outlasted the point it was owed, or
    /// reading resumed after backpressure. It counts only for that silence.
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
        let now = Instant::now();
        Self {
            keepalive,
            last_heard,
            frame_heard: now,
            probed: now,
            answer: None,
        }
    }

    /// When the peer was last heard.
    fn heard(&self) -> Instant {
        self.last_heard.get().max(self.frame_heard)
    }

    /// When the answer to the current silence fell due, if it has.
    fn answer_due(&self) -> Option<Instant> {
        let heard = self.heard();
        self.answer
            .filter(|answer| answer.silence == heard)
            .map(|answer| answer.due)
    }

    /// The answer to the current silence fell due at `due`.
    fn answer_fell_due(&mut self, due: Instant) {
        self.answer = Some(Answer {
            silence: self.heard(),
            due,
        });
    }

    /// Whether the current silence is owed a keepalive by `now`.
    fn is_owed(&self, now: Instant) -> bool {
        self.owed().is_some_and(|owed| now >= owed)
    }

    /// When the next keepalive is due: one interval after the peer was last
    /// heard or probed.
    fn next_probe(&self) -> Option<Instant> {
        later(self.heard().max(self.probed), self.keepalive.interval)
    }

    /// An inbound frame arrived.
    fn heard_from_peer(&mut self) {
        self.frame_heard = Instant::now();
    }

    /// A keepalive is going out now. The first once the silence is owed one
    /// starts the deadline; later ones leave it where it is.
    fn probe_started(&mut self) {
        let now = Instant::now();
        self.probed = now;
        if self.is_owed(now) && self.answer_due().is_none() {
            self.answer_fell_due(now);
        }
    }

    /// Reading resumed after backpressure, during which no answer could be
    /// read: once one is owed, the peer gets a full timeout from now.
    fn reading_resumed(&mut self) {
        let now = Instant::now();
        if self.is_owed(now) {
            self.answer_fell_due(now);
        }
    }

    /// A socket write that began at `write_started` has finished. If it
    /// outlasted the point a keepalive fell owed, it stood in for that
    /// keepalive, so the deadline it set stays: the keepalive sent late after
    /// it does not restart the deadline.
    fn write_finished(&mut self, write_started: Instant) {
        if let Some(owed) = self.owed()
            && Instant::now() >= owed
            && self.answer_due().is_none()
        {
            self.answer_fell_due(write_started.max(owed));
        }
    }

    /// When inbound silence calls for a keepalive.
    fn owed(&self) -> Option<Instant> {
        later(self.heard(), self.keepalive.interval)
    }

    /// When the peer has been silent too long; `None` without a timeout, or
    /// when it would never come. `write_started` is when a write that blocks
    /// keepalives began: it stands in for a keepalive not yet sent.
    fn expiry(&self, write_started: Option<Instant>) -> Option<Instant> {
        let timeout = self.keepalive.timeout?;
        let owed = self.owed()?;
        let due = self
            .answer_due()
            .unwrap_or_else(|| write_started.map_or(owed, |started| started.max(owed)));
        later(due, timeout)
    }

    /// Resolves when a keepalive falls due or the deadline passes, whichever
    /// comes first; a keepalive wins a tie, so a loop that could not run on
    /// time probes before it expires. A keepalive whose time moved while
    /// waiting, because bytes of a frame still arriving were heard, waits
    /// for the new time. With `watch` false the deadline is suspended, as
    /// under receive backpressure.
    async fn due(&self, watch: bool) -> Due {
        loop {
            let probe = self.next_probe();
            let expiry = self.expiry(None).filter(|_| watch);
            let (at, due) = match (probe, expiry) {
                (Some(probe), Some(expiry)) if expiry < probe => (expiry, Due::Expired),
                (Some(probe), _) => (probe, Due::Keepalive),
                (None, Some(expiry)) => (expiry, Due::Expired),
                (None, None) => return pending().await,
            };
            sleep_until(at).await;
            let moved = matches!(due, Due::Keepalive)
                && self.next_probe().is_none_or(|probe| probe > Instant::now());
            if !moved {
                return due;
            }
        }
    }

    /// Resolves once the peer has been silent too long for a loop stuck in a
    /// socket write that began at `write_started`. Never without a timeout.
    async fn silent_too_long(&self, write_started: Instant) {
        match self.expiry(Some(write_started)) {
            Some(at) => sleep_until(at).await,
            None => pending().await,
        }
    }
}

/// Resolves when the peer's silence calls for something, as
/// [`Liveness::due`] says; never without keepalives.
async fn liveness_due(liveness: Option<&Liveness<'_>>, watch: bool) -> Due {
    match liveness {
        Some(liveness) => liveness.due(watch).await,
        None => pending().await,
    }
}

/// `at + by`, or `None` when that is too far ahead to sleep until, so it
/// never falls due. tokio's timer rounds a deadline up to the next
/// millisecond, which must also be representable.
fn later(at: Instant, by: Duration) -> Option<Instant> {
    let deadline = at.checked_add(by)?;
    deadline.checked_add(Duration::from_millis(1))?;
    Some(deadline)
}

/// Whether the loop reads the socket.
enum Mode {
    /// Reading.
    Reading,
    /// A frame waits in the [`EndSlot`] for room in the receive buffer, so
    /// reading stops and the deadline is suspended.
    Holding,
    /// The connection's end was read during a blocked socket write; the loop
    /// handles it next.
    Ending(Ending),
}

/// An inbound item that ends the connection.
enum Ending {
    /// The peer's Close.
    Close(Option<CloseFrame>),
    /// A read error.
    Failed(tungstenite::Error),
    /// The end of the stream.
    Closed,
}

impl Ending {
    /// The ending, if `item` is one.
    fn of(item: InboundItem) -> Result<Self, Message> {
        match item {
            Some(Ok(Message::Close(frame))) => Ok(Self::Close(frame)),
            Some(Ok(message)) => Err(message),
            Some(Err(e)) => Ok(Self::Failed(e)),
            None => Ok(Self::Closed),
        }
    }

    /// The item it was read as.
    fn into_item(self) -> InboundItem {
        match self {
            Self::Close(frame) => Some(Ok(Message::Close(frame))),
            Self::Failed(e) => Some(Err(e)),
            Self::Closed => None,
        }
    }

    /// Why it ends the connection, without answering it: the write that
    /// would carry the answer is the one blocked. A close this side began
    /// becomes [`CloseReason::Local`] in [`final_reason`].
    fn reason(self) -> CloseReason {
        match self {
            Self::Close(frame) => CloseReason::Peer { frame },
            Self::Failed(e) => CloseReason::Socket(Arc::new(e)),
            Self::Closed => CloseReason::Peer { frame: None },
        }
    }
}

/// The loop's view of the inbound side: the socket's read half, the
/// consumer's channel, whether the loop reads, and the peer's liveness.
struct Reader<'a> {
    stream: &'a mut SocketStream,
    sender: &'a mpsc::Sender<Message>,
    end_slot: &'a EndSlot,
    /// `None` without keepalives.
    liveness: Option<Liveness<'a>>,
    mode: Mode,
}

impl Reader<'_> {
    /// The ending read during a blocked write, if there is one; reading
    /// resumes.
    fn take_ending(&mut self) -> Option<Ending> {
        match std::mem::replace(&mut self.mode, Mode::Reading) {
            Mode::Ending(ending) => Some(ending),
            mode => {
                self.mode = mode;
                None
            }
        }
    }

    fn heard_from_peer(&mut self) {
        if let Some(liveness) = &mut self.liveness {
            liveness.heard_from_peer();
        }
    }

    /// The deadline for a loop whose write began at `write_started`, if one
    /// blocks, fired. A frame that arrived while the loop was not scheduled
    /// (a blocked socket write) is the answer, even if the deadline became
    /// ready with it. If the peer was heard since the deadline was set, by
    /// bytes read earlier or by the read just tried (a frame still
    /// arriving), it moved, and there is nothing to do. Otherwise the peer
    /// is presumed dead. The read ignores the task's budget, which the
    /// deadline firing may have spent, so it sees a frame that is waiting.
    fn answer_at_deadline(
        &mut self,
        write_started: Option<Instant>,
    ) -> Result<Option<InboundItem>, CloseReason> {
        if let Some(incoming) = coop::unconstrained(self.stream.next()).now_or_never() {
            return Ok(Some(incoming));
        }
        let moved = self
            .liveness
            .as_ref()
            .and_then(|liveness| liveness.expiry(write_started))
            .is_some_and(|expiry| expiry > Instant::now());
        if moved {
            Ok(None)
        } else {
            Err(deadline_passed())
        }
    }

    /// Hand a data frame to the consumer, or hold it in the [`EndSlot`] while
    /// the receive buffer is full.
    fn deliver(&mut self, frame: Message) -> LoopState {
        match self.sender.try_send(frame) {
            Ok(()) => LoopState::Running,
            Err(TrySendError::Closed(_)) => LoopState::ended(CloseReason::Dropped),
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
    fn room(&mut self, permit: Result<mpsc::Permit<'_, Message>, SendError<()>>) -> LoopState {
        self.mode = Mode::Reading;
        let Ok(permit) = permit else {
            return LoopState::ended(CloseReason::Dropped);
        };
        if let Some(frame) = self.end_slot.held().take() {
            permit.send(frame);
        }
        if let Some(liveness) = &mut self.liveness {
            liveness.reading_resumed();
        }
        LoopState::Running
    }

    /// Record an item read during a blocked write: deliver data, take Pings
    /// and Pongs as heard (tungstenite queues the Pong a Ping is owed), and
    /// keep an ending for the loop to handle next. Only a frame is the peer
    /// heard: an end of stream or a read error leaves the deadline where it
    /// was.
    fn heard_while_writing(&mut self, incoming: InboundItem) -> LoopState {
        if matches!(incoming, Some(Ok(_))) {
            self.heard_from_peer();
        }
        match Ending::of(incoming) {
            Ok(ending) => {
                self.mode = Mode::Ending(ending);
                LoopState::Running
            }
            Err(frame @ (Message::Text(_) | Message::Binary(_))) => self.deliver(frame),
            Err(_) => LoopState::Running,
        }
    }

    /// Drive a socket write while watching the peer. A blocked write can
    /// neither send a keepalive nor read an answer, so with a keepalive
    /// timeout a dead peer would otherwise hang the loop until the OS fails
    /// the socket, and without one inbound frames would wait for the write.
    ///
    /// While the write blocks, the loop keeps reading as
    /// [`Reader::heard_while_writing`] says. A data frame the consumer has no
    /// room for is held, as under receive backpressure: reading stops and the
    /// timeout is suspended until the consumer makes room, when both resume
    /// and the timeout starts over. An ending also stops reading, and is
    /// handled once the write is done. With a timeout, unless a frame is
    /// held, the connection ends once [`Liveness::silent_too_long`] fires: for the ending's reason if one was read, since the peer is not
    /// reading to let the write finish, and otherwise with
    /// [`CloseReason::KeepaliveTimeout`].
    async fn write_watching_peer(&mut self, write: impl Future<Output = LoopState>) -> LoopState {
        let mut watching_since = Instant::now();
        let mut write = pin!(write);
        loop {
            let reading = matches!(self.mode, Mode::Reading);
            let holding = matches!(self.mode, Mode::Holding);
            let silent = async {
                match &self.liveness {
                    Some(liveness) => liveness.silent_too_long(watching_since).await,
                    None => pending().await,
                }
            };
            // The write first: progress it makes is the peer heard, which
            // moves a deadline that fired with it.
            let state = select! {
                biased;
                state = &mut write => {
                    if let Some(liveness) = &mut self.liveness {
                        liveness.write_finished(watching_since);
                    }
                    return self.after_write(state);
                },
                permit = self.sender.reserve(), if holding => {
                    watching_since = Instant::now();
                    self.room(permit)
                },
                incoming = self.stream.next(), if reading => self.heard_while_writing(incoming),
                () = silent, if !holding => {
                    if let Some(ending) = self.take_ending() {
                        return LoopState::ended(ending.reason());
                    }
                    match self.answer_at_deadline(Some(watching_since)) {
                        Ok(Some(incoming)) => self.heard_while_writing(incoming),
                        Ok(None) => LoopState::Running,
                        Err(reason) => LoopState::ended(reason),
                    }
                },
            };
            if let LoopState::Ended(_) = state {
                return state;
            }
        }
    }

    /// The state a finished write leaves. A write that failed after an
    /// ending was read ends the connection for the ending's reason, since it
    /// was read first; the failed send still learns that reason.
    fn after_write(&mut self, state: LoopState) -> LoopState {
        let LoopState::Ended(mut end) = state else {
            return LoopState::Running;
        };
        if let Some(ending) = self.take_ending() {
            end.reason = ending.reason();
        }
        LoopState::Ended(end)
    }

    /// Handle an item read from the socket: deliver data, or end the
    /// connection. tungstenite answers a Ping itself, with a Pong echoing it,
    /// on the next read or write.
    async fn inbound(&mut self, incoming: InboundItem, sink: &mut SocketSink) -> LoopState {
        self.heard_from_peer();
        match handle_incoming(incoming, sink).await {
            Incoming::State(state) => state,
            Incoming::Data(frame) => self.deliver(frame),
        }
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
/// stays there for the receiver to take once the channel has drained. The
/// keepalive timeout is suspended while a frame is held, since no answer can
/// be read, and starts over once it is delivered.
#[cfg_attr(feature = "tracing", instrument(skip(channels, keepalive)))]
pub(crate) async fn socket_loop_split(
    mut channels: LoopChannels,
    mut sink: SocketSink,
    mut stream: SocketStream,
    keepalive: Option<Keepalive>,
    last_heard: Arc<LastHeard>,
) {
    let (Some(receiver), Some(sender)) = (channels.outgoing.as_mut(), channels.inbound.as_ref())
    else {
        unreachable!("the loop's channels are released only by End::finish");
    };
    let closed_here = &mut channels.closed_here;
    let mut reader = Reader {
        stream: &mut stream,
        sender,
        end_slot: &channels.end_slot,
        liveness: keepalive
            .as_ref()
            .map(|keepalive| Liveness::new(keepalive, &last_heard)),
        mode: Mode::Reading,
    };
    let end = loop {
        let state = if let Some(ending) = reader.take_ending() {
            reader.inbound(ending.into_item(), &mut sink).await
        } else {
            let holding = matches!(reader.mode, Mode::Holding);
            select! {
                outgoing_message = receiver.recv() => {
                    reader
                        .write_watching_peer(send_outgoing(outgoing_message, &mut sink, closed_here))
                        .await
                },
                incoming_message = reader.stream.next(), if !holding => {
                    reader.inbound(incoming_message, &mut sink).await
                },
                permit = reader.sender.reserve(), if holding => reader.room(permit),
                due = liveness_due(reader.liveness.as_ref(), !holding) => match due {
                    Due::Keepalive => {
                        let liveness = reader.liveness.as_mut().expect("only keepalives fall due");
                        liveness.probe_started();
                        let keepalive = liveness.keepalive;
                        reader
                            .write_watching_peer(send_keepalive(&mut sink, keepalive))
                            .await
                    }
                    Due::Expired => match reader.answer_at_deadline(None) {
                        Ok(Some(incoming_message)) => {
                            reader.inbound(incoming_message, &mut sink).await
                        }
                        Ok(None) => LoopState::Running,
                        Err(reason) => LoopState::ended(reason),
                    },
                },
            }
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

/// What the inbound stream yields.
type InboundItem = Option<Result<Message, tungstenite::Error>>;

enum Incoming {
    State(LoopState),
    Data(Message),
}

/// A peer silent past the deadline is presumed dead.
fn deadline_passed() -> CloseReason {
    #[cfg(feature = "tracing")]
    error!("No frame from peer within the keepalive timeout");
    CloseReason::KeepaliveTimeout
}

#[cfg_attr(feature = "tracing", instrument)]
async fn handle_incoming(message: InboundItem, sink: &mut SocketSink) -> Incoming {
    match message {
        Some(Ok(message)) => match message {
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

#[cfg_attr(feature = "tracing", instrument(skip(sink)))]
/// Send the keepalive. With a timeout, a custom message goes with an empty
/// Ping, which every peer must answer, so a peer that ignores the custom
/// message is not taken for a dead one.
async fn send_keepalive(sink: &mut SocketSink, keepalive: &Keepalive) -> LoopState {
    #[cfg(feature = "tracing")]
    trace!("No frame from the peer for an interval; sending a keepalive");
    let message = keepalive.message.to_message();
    let sent = if keepalive.timeout.is_some() && keepalive.message != KeepaliveMessage::Ping {
        match sink.feed(message).await {
            Ok(()) => sink.send(KeepaliveMessage::Ping.to_message()).await,
            Err(e) => Err(e),
        }
    } else {
        sink.send(message).await
    };
    match sent {
        Ok(()) => LoopState::Running,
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
            CloseReason::KeepaliveTimeout,
        ));
        let result = send_close(&sender, &end_slot).await;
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
        let codec = Error::Codec("bad payload".into());
        assert_eq!(codec.to_string(), "Codec error");
    }

    #[test]
    fn only_a_close_by_either_side_is_graceful() {
        assert!(CloseReason::Local.is_graceful());
        assert!(CloseReason::Peer { frame: None }.is_graceful());
        assert!(!CloseReason::KeepaliveTimeout.is_graceful());
        assert!(!CloseReason::Dropped.is_graceful());
    }

    #[test]
    fn every_caller_sees_the_reason() {
        for reason in [CloseReason::KeepaliveTimeout, CloseReason::Dropped] {
            let slot = EndSlot::default();
            let (_sender, outgoing) = mpsc::channel(1);
            slot.record(reason, outgoing);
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
        let (socket, _, last_heard) = crate::stamped::connect(format!("ws://{address}"))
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
        let outcome = match reader.answer_at_deadline(None) {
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
        slot.record(CloseReason::Local, mpsc::channel(1).1);
        slot.record(failed(), mpsc::channel(1).1);
        assert!(matches!(slot.reason(), Some(CloseReason::Local)));
    }
}
