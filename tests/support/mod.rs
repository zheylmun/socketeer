//! Shared helpers for the integration tests.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use socketeer::{Bytes, EchoControlMessage, Message, WebSocketStreamType, tungstenite};
use tokio::time::{sleep, timeout};

/// A JSON text frame carrying `EchoControlMessage::Message(text)`.
///
/// # Panics
/// - If serializing an [`EchoControlMessage`] to JSON fails (infallible in practice)
fn echo_text(text: String) -> Message {
    Message::text(serde_json::to_string(&EchoControlMessage::Message(text)).unwrap())
}

/// Probe server for the backpressure tests.
///
/// On connect it immediately sends a burst of five `EchoControlMessage::Message`
/// frames (`"burst-0"`..`"burst-4"`), then waits up to 500ms for a client
/// keepalive [`Message::Ping`]. It sends a final `"alive"` frame ONLY if that
/// ping arrives — so a client whose socket loop is stalled by a full receive
/// buffer (and therefore cannot send keepalives) never receives the marker.
/// After that it pongs and drains until the client closes.
///
/// # Errors
/// - If sending a burst frame, the marker, or a pong fails
/// # Panics
/// - If serializing an [`EchoControlMessage`] to JSON fails (infallible in practice)
pub async fn backpressure_probe_server(
    ws: WebSocketStreamType,
) -> Result<bool, tungstenite::Error> {
    let (mut sink, mut stream) = ws.split();

    for i in 0..5u32 {
        sink.send(echo_text(format!("burst-{i}"))).await?;
    }

    let got_ping = timeout(Duration::from_millis(500), async {
        while let Some(Ok(frame)) = stream.next().await {
            if matches!(frame, Message::Ping(_)) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    if got_ping {
        sink.send(echo_text("alive".to_string())).await?;
    }

    while let Some(Ok(frame)) = stream.next().await {
        match frame {
            Message::Ping(_) => sink.send(Message::Pong(Bytes::new())).await?,
            Message::Close(_) => {
                sink.close().await?;
                break;
            }
            _ => {}
        }
    }
    Ok(true)
}

/// When [`control_then_silent`] sends its one frame: after the client's flood
/// has blocked its write.
pub const CONTROL_FRAME_DELAY: Duration = Duration::from_millis(120);

/// A half-open link that never reads, sends one `frame` after
/// [`CONTROL_FRAME_DELAY`], then goes silent like [`never_reads`].
///
/// # Errors
/// If `frame` cannot be sent.
pub async fn control_then_silent(
    ws: WebSocketStreamType,
    frame: Message,
) -> Result<bool, tungstenite::Error> {
    let (mut sink, _unread) = ws.split();
    sleep(CONTROL_FRAME_DELAY).await;
    sink.send(frame).await?;
    sleep(Duration::from_secs(5)).await;
    Ok(true)
}

/// How long [`slow_close_server`] takes to answer a Close.
pub const CLOSE_REPLY_DELAY: Duration = Duration::from_millis(150);

/// A live peer that reads everything and answers a Close after
/// [`CLOSE_REPLY_DELAY`].
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
pub async fn slow_close_server(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    while let Some(Ok(frame)) = ws.next().await {
        if matches!(frame, Message::Close(_)) {
            sleep(CLOSE_REPLY_DELAY).await;
            // Reading on drives out the close reply tungstenite queued.
            let _ = ws.flush().await;
            while let Some(Ok(_)) = ws.next().await {}
            break;
        }
    }
    Ok(true)
}

/// Interval between [`chatty_server`] frames.
pub const CHATTY_PERIOD: Duration = Duration::from_millis(150);
/// Number of frames [`chatty_server`] sends.
pub const CHATTY_FRAMES: u32 = 6;

/// A peer that sends `"tick-0"`..`"tick-5"` one every [`CHATTY_PERIOD`] and
/// never reads, so it never answers a Ping with a Pong.
///
/// # Errors
/// - If sending a frame fails
/// # Panics
/// - If serializing an [`EchoControlMessage`] to JSON fails (infallible in practice)
pub async fn chatty_server(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    let (mut sink, _unread) = ws.split();
    for i in 0..CHATTY_FRAMES {
        sleep(CHATTY_PERIOD).await;
        sink.send(echo_text(format!("tick-{i}"))).await?;
    }
    sleep(Duration::from_secs(1)).await;
    Ok(true)
}

/// A peer that sends `"burst-0"`..`"burst-2"` on connect, then neither reads
/// nor writes again. Holds the socket for five seconds, then drops it.
///
/// # Errors
/// - If sending a burst frame fails
/// # Panics
/// - If serializing an [`EchoControlMessage`] to JSON fails (infallible in practice)
pub async fn burst_then_silent_server(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    let (mut sink, _unread) = ws.split();
    for i in 0..3u32 {
        sink.send(echo_text(format!("burst-{i}"))).await?;
    }
    sleep(Duration::from_secs(5)).await;
    Ok(true)
}

/// A live peer that sends `"tick-N"` every 50 ms and reads slowly, pausing
/// 250 ms after each frame it reads, so a client uploading large frames
/// blocks in its socket write while the ticks pile up unread.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
#[cfg(not(target_os = "linux"))]
pub async fn ticking_slow_reader(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    let (mut sink, mut stream) = ws.split();
    tokio::spawn(async move {
        for i in 0u64.. {
            sleep(Duration::from_millis(50)).await;
            if sink.send(echo_text(format!("tick-{i}"))).await.is_err() {
                return;
            }
        }
    });
    while let Some(Ok(_)) = stream.next().await {
        sleep(Duration::from_millis(250)).await;
    }
    Ok(true)
}

/// How often [`heartbeat_never_reads`] sends its frame.
const HEARTBEAT_PERIOD: Duration = Duration::from_millis(100);

/// A peer that sends `frame` every [`HEARTBEAT_PERIOD`] for ten seconds and
/// never reads, so it never answers a Close.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
pub async fn heartbeat_never_reads(
    ws: WebSocketStreamType,
    frame: Message,
) -> Result<bool, tungstenite::Error> {
    let (mut sink, _unread) = ws.split();
    for _ in 0..100 {
        sleep(HEARTBEAT_PERIOD).await;
        if sink.send(frame.clone()).await.is_err() {
            break;
        }
    }
    Ok(true)
}

/// A peer that reads until this side's Close, then, after 200 ms, resets
/// the TCP connection without answering it.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn reset_after_close(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    while let Some(Ok(frame)) = ws.next().await {
        if matches!(frame, Message::Close(_)) {
            break;
        }
    }
    sleep(Duration::from_millis(200)).await;
    reset_after_upgrade(ws).await
}

/// How long [`mute_reading_peer`] holds its socket after the client closes
/// its own.
const MUTE_PEER_HOLD: Duration = Duration::from_secs(30);

/// A peer on a plain thread that accepts the upgrade, then reads and
/// discards everything and never writes, so it never answers a Close. The
/// receiver fires when its read sees the client's socket close.
///
/// # Panics
/// - On the peer's thread, if the upgrade request cannot be read or answered
#[must_use]
pub fn mute_reading_peer() -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<()>) {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut socket = tungstenite::accept(socket).unwrap();
        let mut buffer = [0u8; 4096];
        while let Ok(1..) = socket.get_mut().read(&mut buffer) {}
        let _ = closed_tx.send(());
        std::thread::sleep(MUTE_PEER_HOLD);
    });
    (address, closed_rx)
}

/// How long [`late_reader`] waits before it starts reading.
pub const LATE_READER_DELAY: Duration = Duration::from_millis(600);

/// A healthy peer that starts reading only after [`LATE_READER_DELAY`],
/// then reads everything and answers a Close.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
pub async fn late_reader(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    sleep(LATE_READER_DELAY).await;
    // Reading on drives out the close reply tungstenite queues.
    while let Some(Ok(_)) = ws.next().await {}
    Ok(true)
}

/// A peer that reads one frame, then resets the TCP connection.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn reset_after_first_frame(
    mut ws: WebSocketStreamType,
) -> Result<bool, tungstenite::Error> {
    let _ = ws.next().await;
    reset_after_upgrade(ws).await
}

/// Number of frames [`burst_then_slow_close`] sends on connect.
pub const BURST_FRAMES: usize = 8;

/// A peer that sends `"burst-0"`.. on connect, [`BURST_FRAMES`] in all, then
/// behaves as [`slow_close_server`].
///
/// # Errors
/// - If sending a burst frame fails
/// # Panics
/// - If serializing an [`EchoControlMessage`] to JSON fails (infallible in practice)
pub async fn burst_then_slow_close(
    mut ws: WebSocketStreamType,
) -> Result<bool, tungstenite::Error> {
    for i in 0..BURST_FRAMES {
        ws.send(echo_text(format!("burst-{i}"))).await?;
    }
    slow_close_server(ws).await
}

/// A peer that accepts the upgrade, then resets the TCP connection at once.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn reset_after_upgrade(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    let tcp = into_tcp(ws);
    let _ = tcp.set_zero_linger();
    drop(tcp);
    Ok(true)
}

/// A peer that reads until this side's Close, then ends the TCP connection
/// without answering it.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn drop_on_close(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    while let Some(Ok(frame)) = ws.next().await {
        if matches!(frame, Message::Close(_)) {
            break;
        }
    }
    drop(into_tcp(ws));
    Ok(true)
}

/// The TCP connection under a mock server's WebSocket.
///
/// # Panics
/// - If the stream is not plain TCP (the mock server's always is)
pub fn into_tcp(ws: WebSocketStreamType) -> tokio::net::TcpStream {
    let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = ws.into_inner() else {
        unreachable!("the mock server accepts plain TCP")
    };
    tcp
}

/// A peer that never reads and, after `delay`, ends its side of the TCP
/// connection (a FIN, with no Close), then holds the socket open.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn fin_after(
    ws: WebSocketStreamType,
    delay: Duration,
) -> Result<bool, tungstenite::Error> {
    use tokio::io::AsyncWriteExt;
    let mut tcp = into_tcp(ws);
    sleep(delay).await;
    let _ = tcp.shutdown().await;
    sleep(Duration::from_secs(5)).await;
    Ok(true)
}

/// A peer that never reads, so this side's Close stays unanswered.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
pub async fn never_reads(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    let (_sink, _stream) = ws.split();
    sleep(Duration::from_secs(5)).await;
    Ok(true)
}

/// A peer that closes the connection as soon as it opens.
///
/// # Errors
/// If the Close cannot be sent.
pub async fn closes_at_once(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    ws.send(Message::Close(None)).await?;
    while ws.next().await.is_some() {}
    Ok(true)
}

/// A peer that sends a Close, then resets the TCP connection before this
/// side can answer it.
///
/// # Errors
/// If the Close cannot be sent.
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn close_then_reset(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    ws.send(Message::Close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "bye".into(),
    })))
    .await?;
    sleep(Duration::from_millis(30)).await;
    reset_after_upgrade(ws).await
}

/// A peer that never reads; after [`CLOSE_WHILE_FLOODED_DELAY`], once the
/// client's writes have blocked, it sends a Close and resets, as
/// [`close_then_reset`] does.
///
/// # Errors
/// If the Close cannot be sent.
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn close_then_reset_while_unread(
    ws: WebSocketStreamType,
) -> Result<bool, tungstenite::Error> {
    sleep(CLOSE_WHILE_FLOODED_DELAY).await;
    close_then_reset(ws).await
}

/// How long [`close_then_reset_while_unread`] waits before its Close.
pub const CLOSE_WHILE_FLOODED_DELAY: Duration = Duration::from_millis(300);

/// A peer that sends `frame-0`, `frame-1` and `frame-2` at once, then reads
/// until the end, answering a Close.
///
/// # Errors
/// If a frame cannot be sent.
pub async fn three_frames(mut ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    for i in 0..3 {
        ws.send(Message::text(format!("frame-{i}"))).await?;
    }
    while let Some(Ok(_)) = ws.next().await {}
    Ok(true)
}

/// A peer that sends `frame-0`, `frame-1` and `frame-2` at once, then resets
/// the TCP connection.
///
/// # Errors
/// If a frame cannot be sent.
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is)
pub async fn three_frames_then_reset(
    mut ws: WebSocketStreamType,
) -> Result<bool, tungstenite::Error> {
    for i in 0..3 {
        ws.send(Message::text(format!("frame-{i}"))).await?;
    }
    sleep(Duration::from_millis(100)).await;
    reset_after_upgrade(ws).await
}

/// A server that accepts connections until the test ends and sends each one
/// a Close at once.
///
/// # Panics
/// - If the listener cannot bind or accept
pub async fn closing_server() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let tcp = tokio_tungstenite::MaybeTlsStream::Plain(tcp);
                if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
                    let _ = closes_at_once(ws).await;
                }
            });
        }
    });
    address
}

/// A peer that closes with a policy Close as soon as it opens, and reports
/// what came back: the client's Close reply, or how the connection ended.
///
/// # Panics
/// - If the listener cannot bind or accept, or the upgrade fails
pub async fn closing_peer() -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Receiver<Result<Option<Message>, tungstenite::Error>>,
) {
    use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tokio_tungstenite::MaybeTlsStream::Plain(tcp))
            .await
            .unwrap();
        ws.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: "auth failed".into(),
        })))
        .await
        .unwrap();
        let reply = timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("the client neither replied nor hung up");
        let _ = reply_tx.send(reply.transpose());
    });
    (address, reply_rx)
}

/// A peer that sends a Close as soon as it opens, then never reads, so a
/// reply from this side cannot be flushed once its send buffer fills.
///
/// # Errors
/// If the Close cannot be sent.
pub async fn close_then_never_read(
    mut ws: WebSocketStreamType,
) -> Result<bool, tungstenite::Error> {
    ws.send(Message::Close(None)).await?;
    sleep(Duration::from_secs(10)).await;
    Ok(true)
}

/// How often [`slow_fragments`] and [`slow_frame`] send the next piece.
pub const SLOW_PERIOD: Duration = Duration::from_millis(50);

/// How many pieces [`slow_fragments`] and [`slow_frame`] send after the first.
pub const SLOW_PIECES: usize = 12;

/// A peer that never reads, and sends one text message, `a` then
/// [`SLOW_PIECES`] `b`s, as a first frame and a continuation frame every
/// [`SLOW_PERIOD`].
///
/// # Errors
/// If a frame cannot be sent.
pub async fn slow_fragments(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    use tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    let (mut sink, _unread) = ws.split();
    let first = Frame::message(b"a".to_vec(), OpCode::Data(Data::Text), false);
    sink.send(Message::Frame(first)).await?;
    for piece in 1..=SLOW_PIECES {
        sleep(SLOW_PERIOD).await;
        let next = Frame::message(
            b"b".to_vec(),
            OpCode::Data(Data::Continue),
            piece == SLOW_PIECES,
        );
        sink.send(Message::Frame(next)).await?;
    }
    sleep(Duration::from_secs(2)).await;
    Ok(true)
}

/// A peer that never reads, and sends one text frame of [`SLOW_PIECES`] `b`s
/// a byte every [`SLOW_PERIOD`], as over a link slower than the message.
///
/// # Errors
/// Never; the signature matches [`socketeer::get_mock_address`].
///
/// # Panics
/// - If the mock server's stream is not plain TCP (it always is), or a write
///   fails
pub async fn slow_frame(ws: WebSocketStreamType) -> Result<bool, tungstenite::Error> {
    use tokio::io::AsyncWriteExt;
    let mut tcp = into_tcp(ws);
    let length = u8::try_from(SLOW_PIECES).expect("a short frame");
    tcp.write_all(&[0x81, length]).await.unwrap();
    for _ in 0..SLOW_PIECES {
        sleep(SLOW_PERIOD).await;
        tcp.write_all(b"b").await.unwrap();
    }
    sleep(Duration::from_secs(2)).await;
    Ok(true)
}

/// When [`frame_split_across_a_stall`] writes the start of its frame, after
/// the instant it is sent.
pub const SPLIT_FRAME_START: Duration = Duration::from_millis(500);

/// When [`frame_split_across_a_stall`] writes the rest of its frame, after
/// the instant it is sent.
pub const SPLIT_FRAME_REST: Duration = Duration::from_millis(1300);

/// The length of [`frame_split_across_a_stall`]'s binary frame.
pub const SPLIT_FRAME_LENGTH: usize = 100;

/// A peer on its own OS thread, so it keeps writing while the client's
/// runtime is blocked. After the handshake it is silent until it is sent an
/// instant, then writes the header and the first 10 bytes of a
/// [`SPLIT_FRAME_LENGTH`]-byte binary frame at [`SPLIT_FRAME_START`] after
/// it, and the rest at [`SPLIT_FRAME_REST`] after it. Returns the peer's URL
/// and where to send the instant.
///
/// # Panics
/// - If binding, accepting, the handshake or the first write fails
#[must_use]
pub fn frame_split_across_a_stall() -> (String, std::sync::mpsc::Sender<std::time::Instant>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (epoch_tx, epoch_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let tcp = ws.get_mut();
        let Ok(epoch) = epoch_rx.recv() else { return };
        let wait_until = |at: std::time::Instant| {
            std::thread::sleep(at.saturating_duration_since(std::time::Instant::now()));
        };
        wait_until(epoch + SPLIT_FRAME_START);
        let mut head = vec![0x82, u8::try_from(SPLIT_FRAME_LENGTH).unwrap()];
        head.extend_from_slice(&[7; 10]);
        tcp.write_all(&head).unwrap();
        wait_until(epoch + SPLIT_FRAME_REST);
        let _ = tcp.write_all(&[7; SPLIT_FRAME_LENGTH - 10]);
        std::thread::sleep(Duration::from_secs(3));
    });
    (format!("ws://{address}"), epoch_tx)
}
