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
/// [`CONTROL_FRAME_DELAY`], then goes silent like [`silent_server`].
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
fn into_tcp(ws: WebSocketStreamType) -> tokio::net::TcpStream {
    let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = ws.into_inner() else {
        unreachable!("the mock server accepts plain TCP")
    };
    tcp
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
