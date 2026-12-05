//! End-to-end tests that drive a real `Socketeer` against the in-crate mock
//! servers over loopback TCP. These exercise only the public API, so they live
//! here as integration tests rather than inline unit tests.
#![cfg(feature = "mocking")]

use std::time::Duration;

use bytes::Bytes;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

use futures::StreamExt;
use socketeer::{
    CloseReason, Codec, ConnectOptions, ConnectionHandler, EchoControlMessage, Error,
    HandshakeContext, JsonCodec, Keepalive, KeepaliveMessage, NoopHandler, RawCodec, Socketeer,
    auth_echo_server, echo_server, get_mock_address,
};

mod support;

#[cfg(feature = "msgpack")]
use socketeer::{MsgPackCodec, msgpack_echo_server};

type EchoJson = JsonCodec<EchoControlMessage, EchoControlMessage>;

#[tokio::test]
async fn test_server_startup() {
    let _server_address = get_mock_address(echo_server).await;
}

#[tokio::test]
async fn test_connection() {
    let server_address = get_mock_address(echo_server).await;
    let _socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_bad_url() {
    let error: Result<Socketeer<EchoJson>, Error> = Socketeer::connect("Not a URL").await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::UrlParse { .. }));
    // The message names the URL; the parse error is its source.
    assert_eq!(error.to_string(), r#"Failed to parse URL "Not a URL""#);
}

/// Nothing listening at the address: connecting fails as `Connect`.
#[tokio::test]
async fn test_refused_connection_is_a_connect_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let error: Result<Socketeer<EchoJson>, Error> =
        Socketeer::connect(&format!("ws://{address}")).await;
    assert!(
        matches!(error, Err(Error::Connect(_))),
        "got {:?}",
        error.map(drop)
    );
}

#[tokio::test]
async fn test_send_receive() {
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let message = EchoControlMessage::Message("Hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received_message = socketeer.next_message().await.unwrap();
    assert_eq!(message, received_message);
}

#[tokio::test]
async fn test_ping_request() {
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let ping_request = EchoControlMessage::SendPing;
    socketeer.send(ping_request).await.unwrap();
    // The server will respond with a ping request, which Socketeer will transparently respond to
    let message = EchoControlMessage::Message("Hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received_message = socketeer.next_message().await.unwrap();
    assert_eq!(received_message, message);
    // We should send a ping in here
    sleep(Duration::from_millis(2200)).await;
    // Ensure everything shuts down so we exercize the ping functionality fully
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_reconnection() {
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let message = EchoControlMessage::Message("Hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received_message = socketeer.next_message().await.unwrap();
    assert_eq!(message, received_message);
    socketeer = socketeer.reconnect().await.unwrap();
    let message = EchoControlMessage::Message("Hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received_message = socketeer.next_message().await.unwrap();
    assert_eq!(message, received_message);
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_closed_socket() {
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let close_request = EchoControlMessage::Close;
    socketeer.send(close_request.clone()).await.unwrap();
    let response = socketeer.next_message().await;
    assert!(matches!(response.unwrap_err(), Error::Closed { .. }));
    let send_result = socketeer.send(close_request).await;
    assert!(send_result.is_err());
    let error = send_result.unwrap_err();
    println!("Actual Error: {error:#?}");
    assert!(matches!(error, Error::Closed { .. }));
}

#[tokio::test]
async fn test_abrupt_close_surfaces_websocket_error() {
    // When the peer drops the connection without a close handshake, the socket
    // loop ends on a socket error. That real cause must reach the consumer via
    // next_message, not a reason a graceful close would give.
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    socketeer.send(EchoControlMessage::Abort).await.unwrap();
    let err = socketeer.next_message().await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::Closed {
                reason: CloseReason::Socket(_)
            }
        ),
        "expected the underlying socket error, got {err:?}"
    );
}

#[tokio::test]
async fn test_close_request() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_connect_with_default_options() {
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), ConnectOptions::default())
            .await
            .unwrap();
    let message = EchoControlMessage::Message("Hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received_message = socketeer.next_message().await.unwrap();
    assert_eq!(message, received_message);
}

#[tokio::test]
async fn test_raw_codec_message_roundtrip() {
    // Typed send/next_message round-trip when the codec is RawCodec — the
    // codec is identity, so frames pass through unchanged.
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<RawCodec> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let raw_text = r#"{"Message":"raw hello"}"#;
    socketeer
        .send(Message::Text(raw_text.into()))
        .await
        .unwrap();
    let received = socketeer.next_message().await.unwrap();
    assert_eq!(received, Message::Text(raw_text.into()));
}

#[tokio::test]
async fn test_disabled_keepalive() {
    let server_address = get_mock_address(echo_server).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let message = EchoControlMessage::Message("Hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received_message = socketeer.next_message().await.unwrap();
    assert_eq!(message, received_message);
}

#[tokio::test]
async fn test_handler_on_connected() {
    use serde::{Deserialize, Serialize};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    struct AuthResponse {
        status: String,
    }

    struct TestAuthHandler {
        connected_count: Arc<Mutex<u32>>,
    }

    impl<C: Codec> ConnectionHandler<C> for TestAuthHandler {
        async fn on_connected(&mut self, ctx: &mut HandshakeContext<'_, C>) -> Result<(), Error> {
            ctx.send_text(r#"{"action":"auth","token":"test-token"}"#)
                .await?;
            let text = ctx.recv_text().await?;
            let response: AuthResponse = serde_json::from_str(&text).unwrap();
            assert_eq!(response.status, "authenticated");
            let mut count = self.connected_count.lock().await;
            *count += 1;
            Ok(())
        }
    }

    let connected_count = Arc::new(Mutex::new(0u32));
    let handler = TestAuthHandler {
        connected_count: connected_count.clone(),
    };

    let server_address = get_mock_address(auth_echo_server).await;
    let mut socketeer: Socketeer<EchoJson, TestAuthHandler> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        JsonCodec::new(),
        handler,
    )
    .await
    .unwrap();

    assert_eq!(*connected_count.lock().await, 1);

    let message = EchoControlMessage::Message("after auth".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received = socketeer.next_message().await.unwrap();
    assert_eq!(message, received);
}

#[tokio::test]
async fn test_handler_reconnect() {
    use std::sync::Arc;
    use tokio::sync::Mutex;

    struct ReconnectHandler {
        connected_count: Arc<Mutex<u32>>,
        disconnected_count: Arc<Mutex<u32>>,
    }

    impl<C: Codec> ConnectionHandler<C> for ReconnectHandler {
        async fn on_connected(&mut self, ctx: &mut HandshakeContext<'_, C>) -> Result<(), Error> {
            ctx.send_text(r#"{"action":"auth","token":"test-token"}"#)
                .await?;
            let _response = ctx.recv_text().await?;
            let mut count = self.connected_count.lock().await;
            *count += 1;
            Ok(())
        }

        async fn on_disconnected(&mut self) {
            let mut count = self.disconnected_count.lock().await;
            *count += 1;
        }
    }

    let connected_count = Arc::new(Mutex::new(0u32));
    let disconnected_count = Arc::new(Mutex::new(0u32));
    let handler = ReconnectHandler {
        connected_count: connected_count.clone(),
        disconnected_count: disconnected_count.clone(),
    };

    let server_address = get_mock_address(auth_echo_server).await;
    let mut socketeer = Socketeer::<EchoJson, ReconnectHandler>::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        JsonCodec::new(),
        handler,
    )
    .await
    .unwrap();

    assert_eq!(*connected_count.lock().await, 1);
    assert_eq!(*disconnected_count.lock().await, 0);

    // Send a message to verify connection works
    let message = EchoControlMessage::Message("before reconnect".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received = socketeer.next_message().await.unwrap();
    assert_eq!(message, received);

    // Reconnect — handler should fire again
    socketeer = socketeer.reconnect().await.unwrap();

    assert_eq!(*connected_count.lock().await, 2);
    assert_eq!(*disconnected_count.lock().await, 1);

    // Verify connection still works after reconnect
    let message = EchoControlMessage::Message("after reconnect".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received = socketeer.next_message().await.unwrap();
    assert_eq!(message, received);

    socketeer.close().await.unwrap();
}

#[cfg(feature = "msgpack")]
#[tokio::test]
async fn test_msgpack_send_receive() {
    type EchoMsgPack = MsgPackCodec<EchoControlMessage, EchoControlMessage>;

    let server_address = get_mock_address(msgpack_echo_server).await;
    let mut socketeer: Socketeer<EchoMsgPack> =
        Socketeer::connect(&format!("ws://{server_address}"))
            .await
            .unwrap();
    let message = EchoControlMessage::Message("msgpack hello".to_string());
    socketeer.send(message.clone()).await.unwrap();
    let received = socketeer.next_message().await.unwrap();
    assert_eq!(message, received);
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_handler_uses_codec_driven_send_recv() {
    // Exercises HandshakeContext::send / recv (the codec-driven path).
    // Other handler tests only cover the raw send_text / recv_text helpers.
    struct TypedHandshakeHandler;

    impl ConnectionHandler<EchoJson> for TypedHandshakeHandler {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, EchoJson>,
        ) -> Result<(), Error> {
            ctx.send(&EchoControlMessage::Message("handshake".into()))
                .await?;
            let echoed = ctx.recv().await?;
            assert_eq!(echoed, EchoControlMessage::Message("handshake".into()));
            Ok(())
        }
    }

    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson, TypedHandshakeHandler> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        JsonCodec::new(),
        TypedHandshakeHandler,
    )
    .await
    .unwrap();

    // Confirm normal traffic still flows after the typed handshake.
    let message = EchoControlMessage::Message("after handshake".into());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

/// With `RawCodec`, whose decode is the identity, `recv` still reports the
/// peer's close as the end rather than as a frame; and a handler that carries
/// on after it does not get a connection.
#[tokio::test]
async fn test_handshake_recv_close_with_raw_codec() {
    struct CloseExpecting;

    impl ConnectionHandler<RawCodec> for CloseExpecting {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            // Ask the echo server to close (JSON unit-variant for EchoControlMessage::Close).
            ctx.send(&Message::Text(r#""Close""#.into())).await?;
            let err = ctx.recv().await.unwrap_err();
            assert!(matches!(err, Error::Closed { .. }));
            Ok(())
        }
    }

    let server_address = get_mock_address(echo_server).await;
    let result = Socketeer::<RawCodec, CloseExpecting>::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec::new(),
        CloseExpecting,
    )
    .await;
    assert!(
        matches!(
            &result,
            Err(Error::Closed {
                reason: CloseReason::Peer { .. }
            })
        ),
        "got {:?}",
        result.map(drop)
    );
}

/// A handshake that ends in a Close fails connect with that Close, from
/// either side, and every later handshake call reports the same end.
#[tokio::test]
async fn test_handshake_close_fails_connect_with_its_reason() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    /// Reads the peer's Close, ignores the error, and carries on.
    struct IgnoresClose;
    impl ConnectionHandler<RawCodec> for IgnoresClose {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            // The read that meets the peer's Close returns it, with its frame,
            // and later calls report the same end instead of touching the socket.
            let read = ctx.recv_raw().await.map(drop);
            for later in [
                read,
                ctx.send_text("auth").await,
                ctx.recv_raw().await.map(drop),
            ] {
                assert!(
                    matches!(&later, Err(CloseReason::Peer { frame: Some(_), .. })),
                    "got {later:?}"
                );
            }
            Ok(())
        }
    }
    /// Sends its own Close from the handshake.
    struct ClosesHere;
    impl ConnectionHandler<RawCodec> for ClosesHere {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            ctx.send(&Message::Close(None)).await
        }
    }

    let server_address = get_mock_address(|ws| {
        support::control_then_silent(
            ws,
            Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "auth failed".into(),
            })),
        )
    })
    .await;
    let result = Socketeer::<RawCodec, IgnoresClose>::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec,
        IgnoresClose,
    )
    .await;
    assert!(
        matches!(
            &result,
            Err(Error::Closed {
                reason: CloseReason::Peer { frame: Some(frame), .. }
            }) if frame.code == CloseCode::Policy
        ),
        "got {:?}",
        result.map(drop)
    );

    let server_address = get_mock_address(echo_server).await;
    let result = Socketeer::<RawCodec, ClosesHere>::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec,
        ClosesHere,
    )
    .await;
    assert!(
        matches!(
            &result,
            Err(Error::Closed {
                reason: CloseReason::Local
            })
        ),
        "got {:?}",
        result.map(drop)
    );
}

/// A peer's close during the handshake reaches `recv_text` as the peer's
/// close, as it does `recv`, not as an unexpected message.
#[tokio::test]
async fn test_handshake_recv_text_reports_peer_close() {
    struct TextExpecting;

    impl ConnectionHandler<RawCodec> for TextExpecting {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            ctx.send(&Message::Text(r#""Close""#.into())).await?;
            ctx.recv_text().await.map(drop)
        }
    }

    let server_address = get_mock_address(echo_server).await;
    let result: Result<Socketeer<RawCodec, TextExpecting>, _> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec::new(),
        TextExpecting,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(Error::Closed {
                reason: CloseReason::Peer { .. }
            })
        ),
        "got {:?}",
        result.err()
    );
}

#[tokio::test]
async fn test_extra_headers_used() {
    // Cover ConnectOptions::build_request's loop body that copies
    // `extra_headers` onto the upgrade request.
    let server_address = get_mock_address(echo_server).await;
    let options = ConnectOptions::builder()
        .header("X-Test-Header", "socketeer".parse().unwrap())
        .build();
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let message = EchoControlMessage::Message("hi".into());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_auth_handler_bad_token() {
    // Covers auth_echo_server's bad-token branch (sends {"status":"error"}
    // and shuts down). The handler observes the error response, returns
    // Ok, then a subsequent send fails because the server has closed.
    struct BadTokenHandler;

    impl<C: Codec> ConnectionHandler<C> for BadTokenHandler {
        async fn on_connected(&mut self, ctx: &mut HandshakeContext<'_, C>) -> Result<(), Error> {
            ctx.send_text(r#"{"action":"auth","token":"WRONG"}"#)
                .await?;
            let resp = ctx.recv_text().await?;
            assert!(resp.contains("error"));
            Ok(())
        }
    }

    let server_address = get_mock_address(auth_echo_server).await;
    let _socketeer: Socketeer<EchoJson, BadTokenHandler> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        JsonCodec::new(),
        BadTokenHandler,
    )
    .await
    .unwrap();
}

#[cfg(feature = "msgpack")]
#[tokio::test]
async fn test_msgpack_send_ping() {
    // Covers the SendPing arm of msgpack_echo_server.
    type EchoMsgPack = MsgPackCodec<EchoControlMessage, EchoControlMessage>;

    let server_address = get_mock_address(msgpack_echo_server).await;
    let mut socketeer: Socketeer<EchoMsgPack> =
        Socketeer::connect(&format!("ws://{server_address}"))
            .await
            .unwrap();
    socketeer.send(EchoControlMessage::SendPing).await.unwrap();
    // Server replies with a Ping; Socketeer auto-Pongs. Round-trip a real
    // message to confirm the connection is still alive.
    let message = EchoControlMessage::Message("after ping".into());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

#[cfg(feature = "msgpack")]
#[tokio::test]
async fn test_msgpack_close_request() {
    // Covers the Close arm of msgpack_echo_server.
    type EchoMsgPack = MsgPackCodec<EchoControlMessage, EchoControlMessage>;

    let server_address = get_mock_address(msgpack_echo_server).await;
    let mut socketeer: Socketeer<EchoMsgPack> =
        Socketeer::connect(&format!("ws://{server_address}"))
            .await
            .unwrap();
    socketeer.send(EchoControlMessage::Close).await.unwrap();
    let result = socketeer.next_message().await;
    assert!(matches!(result.unwrap_err(), Error::Closed { .. }));
}

#[tokio::test]
async fn test_socketeer_debug_format() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let formatted = format!("{socketeer:?}");
    assert!(formatted.starts_with("Socketeer"));
    assert!(formatted.contains("url"));
}

#[tokio::test]
async fn test_send_raw_next_raw_message() {
    // Cover the raw send/receive escape hatches on a typed (non-RawCodec)
    // connection: send_raw bypasses encoding, next_raw_message bypasses
    // decoding, so we can speak frames the codec wouldn't otherwise
    // produce or accept.
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let raw_text = r#"{"Message":"raw recv"}"#;
    socketeer
        .send_raw(Message::Text(raw_text.into()))
        .await
        .unwrap();
    let frame = socketeer.next_raw_message().await.unwrap();
    assert_eq!(frame, Message::Text(raw_text.into()));
    socketeer.close().await.unwrap();
}

#[cfg(feature = "msgpack")]
#[tokio::test]
async fn test_handshake_send_binary_recv_raw() {
    // Cover HandshakeContext::send_binary by sending a pre-encoded
    // msgpack frame from on_connected and reading the binary echo back
    // via recv_raw.
    struct BinaryHandshake;

    type EchoMsgPack = MsgPackCodec<EchoControlMessage, EchoControlMessage>;

    impl ConnectionHandler<EchoMsgPack> for BinaryHandshake {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, EchoMsgPack>,
        ) -> Result<(), Error> {
            let payload =
                rmp_serde::to_vec_named(&EchoControlMessage::Message("binary".into())).unwrap();
            ctx.send_binary(payload).await?;
            let echo = ctx.recv_raw().await?;
            assert!(matches!(echo, Message::Binary(_)));
            Ok(())
        }
    }

    let server_address = get_mock_address(msgpack_echo_server).await;
    let socketeer: Socketeer<EchoMsgPack, BinaryHandshake> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        MsgPackCodec::new(),
        BinaryHandshake,
    )
    .await
    .unwrap();
    socketeer.close().await.unwrap();
}

#[cfg(feature = "msgpack")]
#[tokio::test]
async fn test_handshake_recv_text_rejects_binary() {
    // Cover the non-Text branch of HandshakeContext::recv_text by pointing
    // it at a server that only speaks binary frames.
    struct ExpectsTextOnBinary;

    type EchoMsgPack = MsgPackCodec<EchoControlMessage, EchoControlMessage>;

    impl ConnectionHandler<EchoMsgPack> for ExpectsTextOnBinary {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, EchoMsgPack>,
        ) -> Result<(), Error> {
            let payload =
                rmp_serde::to_vec_named(&EchoControlMessage::Message("hi".into())).unwrap();
            ctx.send_binary(payload).await?;
            // recv_text must reject the echoed Binary frame.
            let err = ctx.recv_text().await.unwrap_err();
            assert!(matches!(err, Error::UnexpectedMessageType(_)));
            Ok(())
        }
    }

    let server_address = get_mock_address(msgpack_echo_server).await;
    let socketeer: Socketeer<EchoMsgPack, ExpectsTextOnBinary> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        MsgPackCodec::new(),
        ExpectsTextOnBinary,
    )
    .await
    .unwrap();
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_split_round_trip() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    let message = EchoControlMessage::Message("split hello".into());
    tx.send(message.clone()).await.unwrap();
    assert_eq!(rx.next_message().await.unwrap(), message);
    tx.close().await.unwrap();
}

#[tokio::test]
async fn test_split_concurrent_sends_from_clones() {
    // Multiple cloned Tx handles send concurrently; all deliveries observed.
    use std::collections::HashSet;

    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    let tx1 = tx.clone();
    let tx2 = tx.clone();

    let payload1 = "concurrent-a".to_string();
    let payload2 = "concurrent-b".to_string();

    let msg1 = EchoControlMessage::Message(payload1.clone());
    let msg2 = EchoControlMessage::Message(payload2.clone());

    // Spawn two independent tasks, each owning a clone; SocketeerTx is Send + 'static.
    let h1 = tokio::spawn(async move { tx1.send(msg1).await.unwrap() });
    let h2 = tokio::spawn(async move { tx2.send(msg2).await.unwrap() });

    h1.await.unwrap();
    h2.await.unwrap();

    // Drain exactly two echoed messages; order across senders is unspecified.
    let r1 = rx.next_message().await.unwrap();
    let r2 = rx.next_message().await.unwrap();

    let received: HashSet<String> = [r1, r2]
        .into_iter()
        .map(|m| match m {
            EchoControlMessage::Message(s) => s,
            other => panic!("unexpected echo: {other:?}"),
        })
        .collect();
    let expected: HashSet<String> = [payload1, payload2].into_iter().collect();
    assert_eq!(received, expected);

    tx.close().await.unwrap();
}

#[tokio::test]
async fn test_tx_close_ends_receive() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.close().await.unwrap();
    assert!(matches!(
        rx.next_message().await.unwrap_err(),
        Error::Closed { .. }
    ));
}

#[tokio::test]
async fn test_send_unconfirmed_delivers() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    let message = EchoControlMessage::Message("unconfirmed".into());
    // Fire-and-forget: returns once enqueued, no round-trip.
    tx.send_unconfirmed(message.clone()).await.unwrap();
    // The echo server still delivers it.
    assert_eq!(rx.next_message().await.unwrap(), message);
    // Liveness: a confirmed send still round-trips afterward.
    let confirmed = EchoControlMessage::Message("after".into());
    tx.send(confirmed.clone()).await.unwrap();
    assert_eq!(rx.next_message().await.unwrap(), confirmed);
    tx.close().await.unwrap();
}

#[tokio::test]
async fn test_rx_stream_round_trip() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    let message = EchoControlMessage::Message("stream hello".into());
    tx.send(message.clone()).await.unwrap();
    let item = rx.next().await.unwrap().unwrap();
    assert_eq!(item, message);
    tx.close().await.unwrap();
}

#[tokio::test]
async fn test_abrupt_close_reason_reaches_both_halves() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.send(EchoControlMessage::Abort).await.unwrap();
    for _ in 0..2 {
        let received = rx.next_message().await;
        assert!(
            matches!(
                received,
                Err(Error::Closed {
                    reason: CloseReason::Socket(_)
                })
            ),
            "receive half: {received:?}"
        );
    }
    let sent = tx.send(EchoControlMessage::Message("late".into())).await;
    assert!(
        matches!(
            sent,
            Err(Error::Closed {
                reason: CloseReason::Socket(_)
            })
        ),
        "send half: {sent:?}"
    );
}

#[tokio::test]
async fn test_rx_stream_abrupt_close_yields_error_then_ends() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.send(EchoControlMessage::Abort).await.unwrap();
    let err = rx.next().await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Closed {
                reason: CloseReason::Socket(_)
            }
        ),
        "expected a socket error, got {err:?}"
    );
    assert!(rx.next().await.is_none(), "stream must end after the error");
}

#[tokio::test]
async fn test_rx_stream_graceful_close_ends_cleanly() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.close().await.unwrap();
    // Graceful close records no cause, so the stream just ends.
    assert!(rx.next().await.is_none());
}

#[tokio::test]
async fn test_reunite_then_reconnect() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, rx) = socketeer.split();
    let socketeer = rx.reunite(tx).expect("matching halves reunite");
    // Full handle restored: reconnect works.
    let mut socketeer = socketeer.reconnect().await.unwrap();
    let message = EchoControlMessage::Message("after reunite".into());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_reunite_mismatch_returns_halves() {
    // Two separate servers: the mock server's accept loop is serial (it blocks
    // in echo_server until the connection closes), so two concurrent
    // connections must target two addresses or the second connect hangs.
    let addr_a = get_mock_address(echo_server).await;
    let addr_b = get_mock_address(echo_server).await;
    let sock_a: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{addr_a}")).await.unwrap();
    let sock_b: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{addr_b}")).await.unwrap();
    let (tx_a, rx_a) = sock_a.split();
    let (tx_b, rx_b) = sock_b.split();
    // Mismatched halves: rx from A, tx from B.
    let err = rx_a
        .reunite(tx_b)
        .expect_err("mismatched halves must not reunite");
    // Exercise Display and Error trait impls before consuming err by value.
    assert_ne!(err.to_string(), "");
    let _: &dyn std::error::Error = &err;
    let socketeer::ReuniteError { tx: tx_b, rx: rx_a } = err;
    // Both halves survive and reunite with their correct partners.
    let sock_a = rx_a.reunite(tx_a).expect("correct halves reunite");
    let sock_b = rx_b.reunite(tx_b).expect("correct halves reunite");
    sock_a.close().await.unwrap();
    sock_b.close().await.unwrap();
}

#[tokio::test]
async fn test_socketeer_as_stream() {
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let message = EchoControlMessage::Message("direct stream".into());
    socketeer.send(message.clone()).await.unwrap();
    let item = socketeer.next().await.unwrap().unwrap();
    assert_eq!(item, message);
}

#[tokio::test]
async fn test_backpressure_probe_server_delivers_burst_and_marker() {
    // Large buffer (16) > burst (5): no backpressure. Validates the probe
    // server — the client buffers the burst, goes idle, and its keepalive ping
    // prompts the "alive" marker. Passes on the unmodified loop.
    let server_address = get_mock_address(support::backpressure_probe_server).await;
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(Duration::from_millis(100)))
        .build();
    let mut socketeer: Socketeer<EchoJson, NoopHandler, 16> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();

    let mut received = Vec::new();
    for _ in 0..5 {
        match socketeer.next_message().await.unwrap() {
            EchoControlMessage::Message(s) => received.push(s),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(
        received,
        vec!["burst-0", "burst-1", "burst-2", "burst-3", "burst-4"]
    );

    let marker = socketeer.next_message().await.unwrap();
    assert_eq!(marker, EchoControlMessage::Message("alive".to_string()));

    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_binary_custom_keepalive() {
    // A binary keepalive is otherwise unexercised. echo_server silently
    // ignores Binary frames, so the receive queue stays clean and we can
    // verify the connection survives a binary keepalive cycle.
    let server_address = get_mock_address(echo_server).await;
    let options = ConnectOptions::builder()
        .keepalive(
            Keepalive::every(Duration::from_millis(100))
                .message(KeepaliveMessage::Binary(Bytes::from_static(b"keepalive"))),
        )
        .build();
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();

    // Wait long enough for at least a couple of keepalive ticks to fire.
    sleep(Duration::from_millis(350)).await;

    let message = EchoControlMessage::Message("post-keepalive".into());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_backpressure_keeps_protocol_alive() {
    // Small buffer (2) < burst (5) forces backpressure. The client pauses past
    // the keepalive interval before draining; the "alive" marker proves the
    // loop kept firing keepalives WHILE backpressured (the server withholds it
    // if no ping arrives within 500ms). On the pre-backpressure loop the loop
    // is blocked on a full-channel send and sends no ping until the drain at
    // 800ms — past the server's window — so the marker never comes.
    let server_address = get_mock_address(support::backpressure_probe_server).await;
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(Duration::from_millis(100)))
        .build();
    let mut socketeer: Socketeer<EchoJson, NoopHandler, 2> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();

    // Stay paused well past the server's 500ms ping window.
    sleep(Duration::from_millis(800)).await;

    // All five burst frames must arrive, in order — zero loss.
    let mut received = Vec::new();
    for _ in 0..5 {
        match socketeer.next_message().await.unwrap() {
            EchoControlMessage::Message(s) => received.push(s),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(
        received,
        vec!["burst-0", "burst-1", "burst-2", "burst-3", "burst-4"]
    );

    // Marker present => the client kept the protocol alive while backpressured.
    let marker = timeout(Duration::from_secs(2), socketeer.next_message())
        .await
        .expect("alive marker should arrive, not hang")
        .unwrap();
    assert_eq!(marker, EchoControlMessage::Message("alive".to_string()));

    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_backpressure_without_keepalive_preserves_frames() {
    // Small buffer (2) < burst (5) forces backpressure, and keepalives are
    // disabled — exercising the socket loop's backpressure wait with no
    // keepalive arm firing.
    // The consumer pauses, then drains: every burst frame must still arrive in
    // order with zero loss. (No keepalive => no ping => the server never emits
    // the "alive" marker, so we only assert the burst.)
    let server_address = get_mock_address(support::backpressure_probe_server).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let mut socketeer: Socketeer<EchoJson, NoopHandler, 2> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();

    // Let the burst fill the buffer and park the loop in backpressure.
    sleep(Duration::from_millis(200)).await;

    let mut received = Vec::new();
    for _ in 0..5 {
        match timeout(Duration::from_secs(2), socketeer.next_message())
            .await
            .expect("burst frame should arrive, not hang")
            .unwrap()
        {
            EchoControlMessage::Message(s) => received.push(s),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(
        received,
        vec!["burst-0", "burst-1", "burst-2", "burst-3", "burst-4"]
    );

    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_backpressure_allows_outgoing_sends() {
    // Small buffer (2) < burst (5) parks the loop in backpressure while the
    // consumer is not reading. A confirmed send issued in that window must still
    // complete: it exercises the `receiver.recv()` arm of the backpressure loop,
    // proving a slow receiver does not block the outgoing path. After that the
    // held burst still drains in full and in order.
    let server_address = get_mock_address(support::backpressure_probe_server).await;
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(Duration::from_millis(100)))
        .build();
    let mut socketeer: Socketeer<EchoJson, NoopHandler, 2> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();

    // Let the burst fill the buffer and park the loop in backpressure before we
    // send, so the send is serviced from inside the backpressure loop rather
    // than the outer select.
    sleep(Duration::from_millis(200)).await;

    // Confirmed send completes even though the receive buffer is full and the
    // consumer has read nothing.
    socketeer
        .send(EchoControlMessage::Message("while-backpressured".into()))
        .await
        .unwrap();

    let mut received = Vec::new();
    for _ in 0..5 {
        match timeout(Duration::from_secs(2), socketeer.next_message())
            .await
            .expect("burst frame should arrive, not hang")
            .unwrap()
        {
            EchoControlMessage::Message(s) => received.push(s),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(
        received,
        vec!["burst-0", "burst-1", "burst-2", "burst-3", "burst-4"]
    );

    socketeer.close().await.unwrap();
}

const KEEPALIVE: Duration = Duration::from_millis(50);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_millis(200);
/// Upper bound for detecting a silent peer: one interval to the first
/// keepalive, the timeout, and scheduling slack.
const DETECTION_BUDGET: Duration = KEEPALIVE
    .saturating_add(KEEPALIVE_TIMEOUT)
    .saturating_add(Duration::from_millis(200));

/// Whether `error` reports that the keepalive deadline ended the connection.
fn timed_out(error: &Error) -> bool {
    matches!(error, Error::Closed { reason } if reason_timed_out(reason))
}

fn reason_timed_out(reason: &CloseReason) -> bool {
    matches!(reason, CloseReason::KeepaliveTimeout)
}

fn deadline_options() -> ConnectOptions {
    ConnectOptions::builder()
        .keepalive(Keepalive::every(KEEPALIVE).timeout(KEEPALIVE_TIMEOUT))
        .build()
}

/// Connects to the mock server at `server_address` with [`deadline_options`].
async fn connect_with_deadline<C: Codec + Default, const N: usize>(
    server_address: std::net::SocketAddr,
) -> Socketeer<C, NoopHandler, N> {
    Socketeer::connect_with(&format!("ws://{server_address}"), deadline_options())
        .await
        .unwrap()
}

fn interval_options() -> ConnectOptions {
    ConnectOptions::builder()
        .keepalive(Keepalive::every(KEEPALIVE))
        .build()
}

#[tokio::test]
async fn test_keepalive_timeout_ends_silent_connection() {
    let server_address = get_mock_address(support::never_reads).await;
    let mut socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let result = timeout(DETECTION_BUDGET, socketeer.next_message())
        .await
        .expect("a silent peer must be detected within interval + timeout");
    assert!(result.as_ref().is_err_and(timed_out), "got {result:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_surfaces_on_send() {
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let (tx, _rx) = socketeer.split();
    sleep(KEEPALIVE + KEEPALIVE_TIMEOUT * 2).await;
    let result = tx.send(EchoControlMessage::Message("late".into())).await;
    assert!(result.as_ref().is_err_and(timed_out), "got {result:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_kept_by_pongs() {
    // echo_server answers Pings and sends no data.
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    assert!(
        timeout(KEEPALIVE_TIMEOUT * 4, socketeer.next_message())
            .await
            .is_err(),
        "an idle peer that answers pings must not be ended"
    );
    let message = EchoControlMessage::Message("still-here".into());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

/// With a timeout, an unanswered Close also ends as this side's close, once
/// the deadline passes: the timeout bounds the wait, it does not fail it.
#[tokio::test]
async fn test_keepalive_timeout_close_returns_when_the_close_goes_unanswered() {
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let closed = timeout(DETECTION_BUDGET * 2, socketeer.close())
        .await
        .expect("close hung on an unanswered Close");
    assert!(closed.is_ok(), "got {closed:?}");
}

/// Closes through a send half and waits for the receive half's stream to end,
/// then returns the reason the send half reports.
async fn tx_close_reason(
    server_address: std::net::SocketAddr,
    options: ConnectOptions,
) -> Option<CloseReason> {
    let socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.close().await.unwrap();
    while let Some(item) = timeout(DETECTION_BUDGET * 2, rx.next())
        .await
        .expect("stream hung")
    {
        item.unwrap();
    }
    tx.close_reason()
}

/// A close the peer answers ends as this side's.
#[tokio::test]
async fn test_answered_close_is_local() {
    let reason = tx_close_reason(get_mock_address(echo_server).await, interval_options()).await;
    assert!(matches!(reason, Some(CloseReason::Local)), "got {reason:?}");
}

/// A send while this side's Close waits for its reply fails with the reason
/// the connection records.
#[tokio::test]
async fn test_send_while_close_waits_reports_the_recorded_reason() {
    let server_address = get_mock_address(support::never_reads).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let (tx, _rx) = socketeer.split();
    tx.close().await.unwrap();
    let sent = timeout(Duration::from_secs(2), tx.send_raw(Message::text("late")))
        .await
        .expect("send hung");
    assert!(
        matches!(sent, Err(CloseReason::Local)),
        "send returned {sent:?}, recorded {:?}",
        tx.close_reason()
    );
}

/// A send that fails because the connection ended returns only once its
/// reason is recorded, so `close_reason` never says "still open" after it. (A
/// send refused because this side is closing returns `Local` at once.) The
/// window is a race, so this repeats on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_failed_send_returns_after_the_reason_is_recorded() {
    for _ in 0..500 {
        let server_address = get_mock_address(support::closes_at_once).await;
        let options = ConnectOptions::builder().no_keepalive().build();
        let socketeer: Socketeer<RawCodec> = Socketeer::connect_with_codec(
            &format!("ws://{server_address}"),
            options,
            RawCodec,
            NoopHandler,
        )
        .await
        .unwrap();
        let (tx, _rx) = socketeer.split();
        let sent = loop {
            if let Err(reason) = tx.send_raw(Message::text("late")).await {
                break reason;
            }
        };
        assert!(
            tx.close_reason().is_some(),
            "send returned {sent:?} before the reason was recorded"
        );
    }
}

/// Once the connection has ended, a send reports the end, even for a value
/// the codec cannot encode.
#[tokio::test]
async fn test_send_after_the_end_reports_the_end_before_encoding() {
    // serde_json cannot encode a map with non-string keys.
    type Unencodable = std::collections::HashMap<(u8, u8), u8>;
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<JsonCodec<EchoControlMessage, Unencodable>> =
        Socketeer::connect(&format!("ws://{server_address}"))
            .await
            .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.close().await.unwrap();
    while timeout(Duration::from_secs(2), rx.next())
        .await
        .expect("stream hung")
        .is_some()
    {}
    let value = Unencodable::from([((1, 2), 3)]);
    let split_sends = [
        tx.send(value.clone()).await,
        tx.send_unconfirmed(value.clone()).await,
    ];
    let socketeer = rx.reunite(tx).unwrap();
    for sent in split_sends.into_iter().chain([socketeer.send(value).await]) {
        assert!(
            matches!(
                sent,
                Err(Error::Closed {
                    reason: CloseReason::Local
                })
            ),
            "send after the end returned {sent:?}"
        );
    }
}

/// Frames that arrived before the end are still delivered once the reason
/// is recorded; the end is reported after them.
#[tokio::test]
async fn test_frames_received_before_the_end_are_delivered_first() {
    let server_address = get_mock_address(|mut ws| async move {
        futures::SinkExt::send(&mut ws, Message::text("buffered")).await?;
        support::closes_at_once(ws).await
    })
    .await;
    let mut socketeer: Socketeer<RawCodec> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while socketeer.close_reason().is_none() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the connection did not end");
    assert_eq!(
        socketeer.next_raw_message().await.unwrap(),
        Message::text("buffered")
    );
    let end = socketeer.next_raw_message().await;
    assert!(matches!(end, Err(CloseReason::Peer { .. })), "got {end:?}");
}

/// A frame the loop holds while the receive buffer is full is still
/// delivered when the connection ends meanwhile.
#[tokio::test]
async fn test_a_frame_held_under_backpressure_is_delivered_before_the_end() {
    let server_address = get_mock_address(support::three_frames).await;
    let socketeer: Socketeer<RawCodec, NoopHandler, 1> =
        Socketeer::connect(&format!("ws://{server_address}"))
            .await
            .unwrap();
    let (tx, mut rx) = socketeer.split();
    // Let the loop fill the one-slot buffer with frame-0 and hold frame-1.
    sleep(Duration::from_millis(200)).await;
    drop(tx);
    // Let the loop end on the dropped sender before anything is read.
    sleep(Duration::from_millis(100)).await;
    let mut got = Vec::new();
    let end = loop {
        match timeout(Duration::from_secs(2), rx.next_raw_message())
            .await
            .expect("hung")
        {
            Ok(Message::Text(text)) => got.push(text.to_string()),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(error) => break error,
        }
    };
    assert!(matches!(end, CloseReason::Dropped), "{end:?}");
    assert_eq!(got, ["frame-0", "frame-1"]);
}

/// Closing a handle whose receive buffer is full and unread returns once the
/// peer answers, instead of waiting on a consumer that will never read.
#[tokio::test]
async fn test_close_with_a_full_receive_buffer_returns() {
    let server_address = get_mock_address(support::three_frames).await;
    let socketeer: Socketeer<RawCodec, NoopHandler, 1> =
        Socketeer::connect(&format!("ws://{server_address}"))
            .await
            .unwrap();
    sleep(Duration::from_millis(200)).await;
    let closed = timeout(Duration::from_secs(2), socketeer.close())
        .await
        .expect("close hung on a full receive buffer");
    assert!(closed.is_ok(), "got {closed:?}");
}

/// A fire-and-forget send started once the reason is visible is an error,
/// never a silent `Ok`. The window is a race, so this repeats on a
/// multi-thread runtime, and catches a reintroduction only some of the time:
/// more connections would exhaust local ports for the rest of the suite.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_unconfirmed_send_after_the_reason_is_visible_is_an_error() {
    let url = format!("ws://{}", support::closing_server().await);
    for _ in 0..1_000 {
        let Ok(socketeer) = Socketeer::<RawCodec>::connect(&url).await else {
            continue;
        };
        let (tx, _rx) = socketeer.split();
        let sent = tokio::spawn(async move {
            while tx.close_reason().is_none() {
                std::hint::spin_loop();
            }
            tx.send_raw_unconfirmed(Message::text("late")).await
        })
        .await
        .unwrap();
        assert!(sent.is_err(), "a send after the end returned {sent:?}");
    }
}

/// After the runtime that ran the connection shut down, `close_reason()`
/// reports `Dropped`, as `CloseReason::Dropped` documents, and so does
/// closing, rather than panicking.
#[test]
fn test_close_after_the_loops_runtime_shut_down_returns_dropped() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server_address = server_runtime.block_on(get_mock_address(echo_server));
    let loop_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let socketeer: Socketeer<RawCodec> = loop_runtime
        .block_on(Socketeer::connect(&format!("ws://{server_address}")))
        .unwrap();
    drop(loop_runtime);
    assert!(
        matches!(socketeer.close_reason(), Some(CloseReason::Dropped)),
        "got {:?}",
        socketeer.close_reason()
    );
    let other_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let closed = other_runtime.block_on(socketeer.close());
    assert!(
        matches!(closed, Err(CloseReason::Dropped)),
        "got {closed:?}"
    );
}

/// A second close while the first waits for its reply succeeds.
#[tokio::test]
async fn test_second_tx_close_while_the_first_waits_succeeds() {
    let server_address = get_mock_address(support::never_reads).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let (tx, _rx) = socketeer.split();
    let second = tx.clone();
    tx.close().await.unwrap();
    let closed = timeout(Duration::from_secs(2), second.close())
        .await
        .expect("close hung");
    assert!(closed.is_ok(), "got {closed:?}");
}

/// Closing the send half after the peer closed succeeds.
#[tokio::test]
async fn test_tx_close_after_the_peer_closed_succeeds() {
    let server_address = get_mock_address(support::closes_at_once).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    while timeout(Duration::from_secs(2), rx.next())
        .await
        .expect("stream hung")
        .is_some()
    {}
    assert!(matches!(rx.close_reason(), Some(CloseReason::Peer { .. })));
    let closed = tx.close().await;
    assert!(closed.is_ok(), "got {closed:?}");
}

/// A peer that closes and then resets the connection before this side's
/// reply goes out still ended it as the peer, with its frame.
#[tokio::test]
async fn test_peer_close_then_reset_is_peer() {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    struct WaitsOut;
    impl ConnectionHandler<RawCodec> for WaitsOut {
        async fn on_connected(
            &mut self,
            _ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            // Let the Close and the reset both land before the loop reads.
            sleep(Duration::from_millis(100)).await;
            Ok(())
        }
    }
    let server_address = get_mock_address(support::close_then_reset).await;
    let mut socketeer: Socketeer<RawCodec, WaitsOut> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec,
        WaitsOut,
    )
    .await
    .unwrap();
    let _ = timeout(Duration::from_secs(2), socketeer.next_raw_message())
        .await
        .expect("hung");
    let reason = socketeer.close_reason();
    assert!(
        matches!(&reason, Some(CloseReason::Peer { frame: Some(frame), .. })
            if frame.code == CloseCode::Away),
        "got {reason:?}"
    );
}

/// A close code a peer may not send is reported as a protocol error, as
/// `CloseReason::Peer`'s frame documents.
#[tokio::test]
async fn test_peer_close_with_a_reserved_code_reports_protocol() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    let server_address = get_mock_address(|ws| {
        support::control_then_silent(
            ws,
            Message::Close(Some(CloseFrame {
                code: CloseCode::Status,
                reason: "bye".into(),
            })),
        )
    })
    .await;
    let mut socketeer: Socketeer<RawCodec> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let _ = timeout(Duration::from_secs(2), socketeer.next_raw_message())
        .await
        .expect("hung");
    let reason = socketeer.close_reason();
    assert!(
        matches!(&reason, Some(CloseReason::Peer { frame: Some(frame), .. })
            if frame.code == CloseCode::Protocol),
        "got {reason:?}"
    );
}

/// A Close sent as a raw close frame is this side's close, like any other.
#[tokio::test]
async fn test_close_sent_as_a_raw_frame_ends_local() {
    use tokio_tungstenite::tungstenite::protocol::{
        CloseFrame,
        frame::{Frame, coding::CloseCode},
    };
    let server_address = get_mock_address(echo_server).await;
    let mut socketeer: Socketeer<RawCodec> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let close = Frame::close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "bye".into(),
    }));
    socketeer.send_raw(Message::Frame(close)).await.unwrap();
    let end = timeout(Duration::from_secs(2), socketeer.next_raw_message())
        .await
        .expect("hung");
    assert!(end.is_err(), "got {end:?}");
    let reason = socketeer.close_reason();
    assert!(matches!(reason, Some(CloseReason::Local)), "got {reason:?}");
}

/// A peer that ends the connection without answering this side's Close
/// still ends as this side's close, not a socket failure.
#[tokio::test]
async fn test_close_the_peer_drops_is_local() {
    let reason = tx_close_reason(
        get_mock_address(support::drop_on_close).await,
        interval_options(),
    )
    .await;
    assert!(matches!(reason, Some(CloseReason::Local)), "got {reason:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_kept_by_pongs_after_the_loop_stalls() {
    // A stalled runtime leaves the idle clock stale. The keepalive the loop
    // then sends must still get its full timeout, not race an already-due
    // silence check. Each connection's loop picks between the two at random,
    // so several connections make a regression all but certain to show.
    let mut connections = Vec::new();
    for _ in 0..10 {
        let server_address = get_mock_address(echo_server).await;
        let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
        connections.push(socketeer);
    }
    sleep(KEEPALIVE / 2).await;
    // Block the single-threaded runtime past one interval plus the timeout.
    std::thread::sleep((KEEPALIVE + KEEPALIVE_TIMEOUT) * 2);
    let results = futures::future::join_all(
        connections
            .iter_mut()
            .map(|socketeer| timeout(KEEPALIVE_TIMEOUT * 2, socketeer.next_message())),
    )
    .await;
    for result in results {
        assert!(
            result.is_err(),
            "a peer that answers pings must not be ended: {result:?}"
        );
    }
}

#[tokio::test]
async fn test_keepalive_timeout_kept_by_data_without_pongs() {
    // Frames arrive slower than the keepalive interval, so keepalives go out
    // and are never ponged, but each frame lands inside the timeout.
    const { assert!(support::CHATTY_PERIOD.as_millis() > KEEPALIVE.as_millis()) };
    const { assert!(support::CHATTY_PERIOD.as_millis() < KEEPALIVE_TIMEOUT.as_millis()) };
    let server_address = get_mock_address(support::chatty_server).await;
    let mut socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    for i in 0..support::CHATTY_FRAMES {
        assert_eq!(
            socketeer.next_message().await.unwrap(),
            EchoControlMessage::Message(format!("tick-{i}"))
        );
    }
}

#[tokio::test]
async fn test_keepalive_timeout_kept_by_custom_keepalive_reply() {
    // echo_server echoes the custom keepalive back as a Text frame; no Pong.
    let keepalive = EchoControlMessage::Message("tic".into());
    let options = ConnectOptions::builder()
        .keepalive(
            Keepalive::every(KEEPALIVE)
                .message(KeepaliveMessage::Text(
                    serde_json::to_string(&keepalive).unwrap().into(),
                ))
                .timeout(KEEPALIVE_TIMEOUT),
        )
        .build();
    let mut socketeer: Socketeer<EchoJson> = Socketeer::connect_with(
        &format!("ws://{}", get_mock_address(echo_server).await),
        options,
    )
    .await
    .unwrap();
    let started = tokio::time::Instant::now();
    while started.elapsed() < KEEPALIVE_TIMEOUT * 4 {
        assert_eq!(socketeer.next_message().await.unwrap(), keepalive);
    }
    socketeer.close().await.unwrap();
}

/// A peer that ignores the custom keepalive and only answers Pings, as a
/// standard server does: the timeout sends a Ping with the custom message, so
/// the peer is kept.
#[tokio::test]
async fn test_keepalive_timeout_kept_by_a_peer_that_ignores_the_custom_keepalive() {
    let options = ConnectOptions::builder()
        .keepalive(
            Keepalive::every(KEEPALIVE)
                .message(KeepaliveMessage::Text("tic".into()))
                .timeout(KEEPALIVE_TIMEOUT),
        )
        .build();
    let socketeer: Socketeer<RawCodec> =
        Socketeer::connect_with(&fast_reader_that_pongs(), options)
            .await
            .unwrap();
    let (_tx, mut rx) = socketeer.split();
    let next = timeout(KEEPALIVE_TIMEOUT * 4, rx.next_raw_message()).await;
    assert!(
        next.is_err(),
        "a peer that answers pings was ended: {next:?}"
    );
}

#[tokio::test]
async fn test_keepalive_timeout_paused_under_backpressure() {
    // Small buffer (2) < burst (5): the loop holds burst-2 and stops reading.
    // The consumer stays away far longer than the timeout; the live peer's
    // pongs sit unread behind the burst, so only the backpressure exemption
    // keeps the connection up.
    let server_address = get_mock_address(support::backpressure_probe_server).await;
    let mut socketeer: Socketeer<EchoJson, NoopHandler, 2> =
        connect_with_deadline(server_address).await;
    sleep(KEEPALIVE_TIMEOUT * 4).await;

    let mut received = Vec::new();
    for _ in 0..5 {
        match socketeer.next_message().await.unwrap() {
            EchoControlMessage::Message(s) => received.push(s),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(
        received,
        vec!["burst-0", "burst-1", "burst-2", "burst-3", "burst-4"]
    );
    assert_eq!(
        socketeer.next_message().await.unwrap(),
        EchoControlMessage::Message("alive".to_string())
    );
    // Reading resumed against a live peer: the connection outlives a fresh timeout.
    assert!(
        timeout(KEEPALIVE_TIMEOUT * 2, socketeer.next_message())
            .await
            .is_err()
    );
    socketeer.close().await.unwrap();
}

#[tokio::test]
async fn test_no_keepalive_timeout_keeps_silent_connection() {
    // Default (None): a silent peer is not detected, as in 0.5.0.
    let server_address = get_mock_address(support::never_reads).await;
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), interval_options())
            .await
            .unwrap();
    assert!(
        timeout(KEEPALIVE_TIMEOUT * 4, socketeer.next_message())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_keepalive_timeout_restarts_after_backpressure() {
    // Buffer (2) < burst (3): burst-2 is held while the consumer is away, and
    // keepalives sent meanwhile go unanswered. Once the consumer reads again
    // the timeout starts over: the peer gets a full timeout before the
    // connection is ended, not an instant failure from time spent waiting on
    // the consumer.
    let server_address = get_mock_address(support::burst_then_silent_server).await;
    let mut socketeer: Socketeer<EchoJson, NoopHandler, 2> =
        connect_with_deadline(server_address).await;
    sleep(KEEPALIVE_TIMEOUT * 4).await;

    for i in 0..3 {
        assert_eq!(
            socketeer.next_message().await.unwrap(),
            EchoControlMessage::Message(format!("burst-{i}"))
        );
    }
    assert!(
        timeout(KEEPALIVE_TIMEOUT / 2, socketeer.next_message())
            .await
            .is_err(),
        "the timeout must start over when reading resumes"
    );
    let result = timeout(KEEPALIVE_TIMEOUT * 2, socketeer.next_message())
        .await
        .expect("the silent peer is still detected after the restart");
    assert!(result.as_ref().is_err_and(timed_out), "got {result:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_despite_outgoing_sends() {
    // The consumer sends more often than the keepalive interval. Outgoing
    // traffic must not postpone the keepalive that detects the dead peer.
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let (tx, mut rx) = socketeer.split();
    let sender = tokio::spawn(async move {
        loop {
            if let Err(error) = tx
                .send_unconfirmed(EchoControlMessage::Message("x".into()))
                .await
            {
                return error;
            }
            sleep(KEEPALIVE / 3).await;
        }
    });
    let received = timeout(DETECTION_BUDGET, rx.next_message())
        .await
        .expect("a silent peer must be detected within interval + timeout");
    let sent = timeout(DETECTION_BUDGET, sender)
        .await
        .expect("the sender sees the ended connection")
        .unwrap();
    // The timeout is sticky: both halves report it.
    assert!(
        received.as_ref().is_err_and(timed_out) && timed_out(&sent),
        "received {received:?}, sent {sent:?}"
    );
}

#[tokio::test]
async fn test_keepalive_timeout_kept_by_data_while_send_blocks() {
    // The consumer uploads large frames to a live peer that drains slowly, so
    // the loop's socket write blocks for longer than the timeout while the
    // peer's ticks wait unread. A frame already waiting when the write returns
    // is an answer: the connection must not be ended.
    let server_address = get_mock_address(support::ticking_slow_reader).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let (tx, mut rx) = socketeer.split();
    let sender = flood(tx);
    let reader = async {
        loop {
            if let Err(error) = rx.next_message().await {
                return error;
            }
        }
    };
    let outcome = timeout(Duration::from_secs(10), reader).await;
    sender.abort();
    assert!(outcome.is_err(), "a live peer was ended: {outcome:?}");
}

/// A timeout of `Duration::MAX` means "effectively never": the connection must
/// stay usable after keepalives are sent to a live echo peer, and still close.
#[tokio::test]
async fn test_keepalive_timeout_duration_max_keeps_connection() {
    let server_address = get_mock_address(echo_server).await;
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(KEEPALIVE).timeout(Duration::MAX))
        .build();
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    sleep(KEEPALIVE * 4).await;
    let message = EchoControlMessage::Message("still here".to_string());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
    socketeer.close().await.unwrap();
}

/// A huge keepalive interval with a timeout set must not kill the connection.
#[tokio::test]
async fn test_keepalive_interval_duration_max_with_timeout_keeps_connection() {
    let server_address = get_mock_address(echo_server).await;
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(Duration::MAX).timeout(Duration::from_secs(1)))
        .build();
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    sleep(Duration::from_millis(100)).await;
    let message = EchoControlMessage::Message("still here".to_string());
    socketeer.send(message.clone()).await.unwrap();
    assert_eq!(socketeer.next_message().await.unwrap(), message);
}

#[tokio::test]
async fn test_keepalive_timeout_survives_close_for_send_clones() {
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let (tx, rx) = socketeer.split();
    let tx_clone = tx.clone();
    let socketeer = rx.reunite(tx).unwrap();
    sleep(DETECTION_BUDGET * 2).await;
    let closed = socketeer.close().await;
    assert!(
        closed.as_ref().is_err_and(reason_timed_out),
        "close: {closed:?}"
    );
    let sent = tx_clone
        .send(EchoControlMessage::Message("late".into()))
        .await;
    assert!(sent.as_ref().is_err_and(timed_out), "clone send: {sent:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_reported_to_every_handle() {
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let (tx, mut rx) = socketeer.split();
    let other_tx = tx.clone();
    sleep(DETECTION_BUDGET).await;

    let first = tx.send(EchoControlMessage::Message("late".into())).await;
    assert!(first.as_ref().is_err_and(timed_out), "got {first:?}");
    let second = other_tx
        .send_unconfirmed(EchoControlMessage::Message("late".into()))
        .await;
    assert!(second.as_ref().is_err_and(timed_out), "got {second:?}");
    let closed = tx.close().await;
    assert!(
        closed.as_ref().is_err_and(reason_timed_out),
        "got {closed:?}"
    );

    // The stream reports the cause once, then ends.
    let item = rx.next().await;
    assert!(
        matches!(&item, Some(Err(e)) if timed_out(e)),
        "got {item:?}"
    );
    assert!(rx.next().await.is_none());
}

/// Floods a peer that never reads with 1 MiB frames until the connection ends,
/// so the loop's socket write blocks once the kernel buffers fill.
fn flood(tx: socketeer::SocketeerTx<EchoJson>) -> tokio::task::JoinHandle<CloseReason> {
    // Encode once: clones of a text frame share its buffer, so the flood costs
    // the test's single thread nothing beyond the sends themselves.
    let frame = Message::text("x".repeat(1 << 20));
    tokio::spawn(async move {
        loop {
            if let Err(error) = tx.send_raw_unconfirmed(frame.clone()).await {
                return error;
            }
        }
    })
}

/// Floods `socketeer`'s peer so the loop's socket write blocks, and returns
/// the first thing the receive half reads, which must come within `budget`.
async fn read_while_flooding(
    socketeer: Socketeer<EchoJson>,
    budget: Duration,
) -> Result<EchoControlMessage, Error> {
    let (tx, mut rx) = socketeer.split();
    let sender = flood(tx);
    let received = timeout(budget, rx.next_message())
        .await
        .expect("the connection must end within the budget while a write blocks");
    sender.abort();
    received
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_while_write_blocks() {
    // The write blocks before any keepalive goes out: a dead peer is held to
    // one interval plus the timeout of inbound silence.
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let received = read_while_flooding(socketeer, DETECTION_BUDGET * 2).await;
    assert!(received.as_ref().is_err_and(timed_out), "got {received:?}");
}

/// Without keepalives, a data frame the peer sends while the loop's write is
/// blocked is still delivered: a blocked write never blocks reading.
#[tokio::test]
async fn test_data_delivered_while_write_blocks_without_keepalives() {
    let tick = EchoControlMessage::Message("tick".into());
    let frame = Message::text(serde_json::to_string(&tick).unwrap());
    let server_address =
        get_mock_address(move |ws| support::control_then_silent(ws, frame.clone())).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let received = read_while_flooding(socketeer, support::CONTROL_FRAME_DELAY * 4).await;
    assert_eq!(received.unwrap(), tick);
}

/// Floods a peer that sends one control `frame` while the write is blocked
/// and then goes silent, and returns what the receive half reads.
async fn read_after_control_frame(frame: Message) -> Result<EchoControlMessage, Error> {
    let server_address =
        get_mock_address(move |ws| support::control_then_silent(ws, frame.clone())).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    read_while_flooding(
        socketeer,
        support::CONTROL_FRAME_DELAY + DETECTION_BUDGET * 2,
    )
    .await
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_after_ping_while_write_blocks() {
    let received = read_after_control_frame(Message::Ping(Bytes::new())).await;
    assert!(received.as_ref().is_err_and(timed_out), "got {received:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_after_pong_while_write_blocks() {
    let received = read_after_control_frame(Message::Pong(Bytes::new())).await;
    assert!(received.as_ref().is_err_and(timed_out), "got {received:?}");
}

/// A Close from a peer that then stops reading, received while a write
/// blocks, ends the connection as the peer's close within the deadline.
#[tokio::test]
async fn test_peer_close_while_write_blocks_ends_within_deadline() {
    let received = read_after_control_frame(Message::Close(None)).await;
    assert!(
        matches!(
            received,
            Err(Error::Closed {
                reason: CloseReason::Peer { frame: None, .. }
            })
        ),
        "got {received:?}"
    );
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_when_write_blocks_after_keepalive() {
    // A keepalive goes out unanswered first, arming the deadline; the write
    // that then blocks must not hide it.
    let server_address = get_mock_address(support::never_reads).await;
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    sleep(KEEPALIVE * 2).await;
    let received = read_while_flooding(socketeer, DETECTION_BUDGET * 2).await;
    assert!(received.as_ref().is_err_and(timed_out), "got {received:?}");
}

/// A burst fills a two-frame receive buffer while a write to the peer blocks,
/// then the peer goes silent. Once the consumer drains the buffer, it must get
/// every frame and then the timeout. `flood_first` blocks the write before the
/// burst lands rather than while a frame waits for room.
async fn assert_detected_after_buffer_drains(flood_first: bool) {
    let server_address = get_mock_address(support::burst_then_silent_server).await;
    let socketeer: Socketeer<EchoJson, NoopHandler, 2> =
        connect_with_deadline(server_address).await;
    let (tx, mut rx) = socketeer.split();
    if !flood_first {
        // Let the burst land, so its last frame waits for room.
        sleep(Duration::from_millis(30)).await;
    }
    let sender = flood(tx);
    sleep(Duration::from_millis(30)).await;
    let started = tokio::time::Instant::now();
    let outcome = timeout(DETECTION_BUDGET * 4, async {
        let mut got = Vec::new();
        loop {
            match rx.next_message().await {
                Ok(m) => got.push(m),
                Err(e) => return (got, e),
            }
        }
    })
    .await;
    let elapsed = started.elapsed();
    sender.abort();
    let (got, error) = outcome.unwrap_or_else(|_| {
        panic!(
            "consumer drained its buffer but the silent peer was not detected within {:?}",
            DETECTION_BUDGET * 4
        )
    });
    assert_eq!(got.len(), 3, "a frame was lost: {got:?}");
    assert!(timed_out(&error), "got {error:?} after {elapsed:?}");
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_after_buffer_drains_mid_write() {
    assert_detected_after_buffer_drains(false).await;
}

#[tokio::test]
async fn test_keepalive_timeout_detects_silent_peer_after_buffer_fills_mid_write() {
    assert_detected_after_buffer_drains(true).await;
}

/// A stream that ends on a peer close leaves the peer's close frame readable
/// through `close_reason`, on the whole handle and on the receive half.
#[tokio::test]
async fn stream_end_leaves_the_close_reason_readable() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    for split in [false, true] {
        let frame = Message::Close(Some(CloseFrame {
            code: CloseCode::Away,
            reason: "bye".into(),
        }));
        let server_address =
            get_mock_address(move |ws| support::control_then_silent(ws, frame.clone())).await;
        let mut socketeer: Socketeer<EchoJson> =
            Socketeer::connect(&format!("ws://{server_address}"))
                .await
                .unwrap();
        assert!(socketeer.close_reason().is_none());
        let reason = if split {
            let (_tx, mut rx) = socketeer.split();
            assert!(
                timeout(Duration::from_secs(2), rx.next())
                    .await
                    .unwrap()
                    .is_none()
            );
            rx.close_reason()
        } else {
            assert!(
                timeout(Duration::from_secs(2), socketeer.next())
                    .await
                    .unwrap()
                    .is_none()
            );
            socketeer.close_reason()
        };
        assert!(
            matches!(
                &reason,
                Some(CloseReason::Peer { frame: Some(CloseFrame { code: CloseCode::Away, reason }), .. })
                    if reason.as_str() == "bye"
            ),
            "got {reason:?}"
        );
    }
}

/// Cancelling a confirmed send after it was queued, as a `timeout` or
/// `select!` around it does, leaves the connection open.
#[tokio::test]
async fn test_cancelled_send_keeps_the_connection() {
    let server_address = get_mock_address(echo_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    {
        let send = socketeer.send(EchoControlMessage::Message("cancelled".into()));
        futures::pin_mut!(send);
        // One poll queues the message; then the future is dropped.
        assert!(futures::poll!(send).is_pending());
    }
    sleep(Duration::from_millis(50)).await;
    let after = socketeer
        .send(EchoControlMessage::Message("next".into()))
        .await;
    assert!(
        after.is_ok(),
        "a cancelled send ended the connection: {after:?}"
    );
    socketeer.close().await.unwrap();
}

/// Drops the TCP connection right after the upgrade, without a Close.
async fn drop_without_close(
    ws: socketeer::WebSocketStreamType,
) -> Result<bool, socketeer::tungstenite::Error> {
    drop(ws);
    Ok(true)
}

/// A handler that reads an optional welcome frame, carrying on if it fails.
struct OptionalWelcome {
    reads: usize,
}

impl ConnectionHandler<RawCodec> for OptionalWelcome {
    async fn on_connected(
        &mut self,
        ctx: &mut HandshakeContext<'_, RawCodec>,
    ) -> Result<(), Error> {
        for _ in 0..self.reads {
            let read = ctx.recv_raw().await;
            assert!(
                matches!(&read, Err(CloseReason::Socket(_))),
                "a failed read reported as {read:?}"
            );
        }
        Ok(())
    }
}

/// A peer that drops the connection during the handshake, which a handler
/// tolerates, has not closed it, and there is no connection to hand back:
/// connect fails with the read's own socket failure.
#[tokio::test]
async fn test_abrupt_end_during_handshake_fails_connect() {
    for reads in [1, 2] {
        let server_address = get_mock_address(drop_without_close).await;
        let result = Socketeer::<RawCodec, _>::connect_with_codec(
            &format!("ws://{server_address}"),
            ConnectOptions::default(),
            RawCodec,
            OptionalWelcome { reads },
        )
        .await;
        // The reason is the read's own failure, not a stand-in for it.
        assert!(
            matches!(
                &result,
                Err(Error::Closed {
                    reason: CloseReason::Socket(error)
                }) if !matches!(**error, socketeer::tungstenite::Error::AlreadyClosed)
            ),
            "got {:?}",
            result.map(drop)
        );
    }
}

/// After a handshake read fails, a send reports that failure even when its
/// value would not encode.
#[tokio::test]
async fn test_handshake_send_after_a_failure_reports_the_failure() {
    type BadKeys = std::collections::HashMap<Vec<u8>, u8>;
    type BadCodec = JsonCodec<EchoControlMessage, BadKeys>;
    struct SendsAfterFailure;
    impl ConnectionHandler<BadCodec> for SendsAfterFailure {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, BadCodec>,
        ) -> Result<(), Error> {
            let _ = ctx.recv_raw().await;
            let unencodable = BadKeys::from([(vec![1], 1)]);
            let sent = ctx.send(&unencodable).await;
            assert!(
                matches!(
                    &sent,
                    Err(Error::Closed {
                        reason: CloseReason::Socket(_)
                    })
                ),
                "a send after the failure reported {sent:?}"
            );
            Ok(())
        }
    }
    let server_address = get_mock_address(drop_without_close).await;
    let result = Socketeer::<BadCodec, _>::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        BadCodec::default(),
        SendsAfterFailure,
    )
    .await;
    assert!(result.is_err());
}

/// A close that finds the peer already closed the connection succeeds: the
/// connection ended gracefully, as the caller asked.
#[tokio::test]
async fn test_close_after_the_peer_closed_succeeds() {
    let server_address =
        get_mock_address(|ws| support::control_then_silent(ws, Message::Close(None))).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    sleep(support::CONTROL_FRAME_DELAY * 2).await;
    assert!(
        matches!(
            socketeer.close_reason(),
            Some(CloseReason::Peer { frame: None, .. })
        ),
        "got {:?}",
        socketeer.close_reason()
    );
    let closed = socketeer.close().await;
    assert!(closed.is_ok(), "got {closed:?}");
}

/// A send after this side's close is refused with the reason the connection
/// then ends with, even when the peer resets instead of answering.
#[tokio::test]
async fn test_send_after_close_refused_with_the_final_reason() {
    let server_address = get_mock_address(support::reset_after_close).await;
    let socketeer: Socketeer<RawCodec> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.close().await.unwrap();
    let refused = tx.send_raw(Message::text("after close")).await;
    assert!(
        matches!(refused, Err(CloseReason::Local)),
        "got {refused:?}"
    );
    while let Ok(Ok(_)) = timeout(Duration::from_secs(3), rx.next_raw_message()).await {}
    assert!(
        matches!(rx.close_reason(), Some(CloseReason::Local)),
        "got {:?}",
        rx.close_reason()
    );
}

/// A fire-and-forget send after this side's close is refused at once, as a
/// confirmed one is, rather than queued and silently dropped.
#[tokio::test]
async fn test_unconfirmed_send_after_close_is_refused() {
    let server_address = get_mock_address(support::slow_close_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, _rx) = socketeer.split();
    tx.close().await.unwrap();
    let late = tx
        .send_unconfirmed(EchoControlMessage::Message("late".into()))
        .await;
    assert!(
        matches!(
            late,
            Err(Error::Closed {
                reason: CloseReason::Local
            })
        ),
        "got {late:?}"
    );
}

/// A second close from a clone, while the first waits for the peer's reply,
/// succeeds: the connection has not ended, and the close is under way.
#[tokio::test]
async fn test_second_close_while_closing_succeeds() {
    let server_address = get_mock_address(support::slow_close_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, _rx) = socketeer.split();
    let other = tx.clone();
    tx.close().await.unwrap();
    let second = other.close().await;
    assert!(second.is_ok(), "got {second:?}");
}

/// A close cancelled while it waits for room to queue its Close begins
/// nothing: sends still go out, and a later close still closes.
#[tokio::test]
async fn test_cancelled_close_begins_nothing() {
    let server_address = get_mock_address(support::late_reader).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let socketeer: Socketeer<EchoJson, NoopHandler, 1> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let (tx, rx) = socketeer.split();
    let sender = flood(tx.clone());
    sleep(Duration::from_millis(150)).await;
    sender.abort();
    let _ = sender.await;
    assert!(
        timeout(Duration::from_millis(50), tx.close())
            .await
            .is_err(),
        "precondition: the close waits for room behind the blocked write"
    );
    sleep(support::LATE_READER_DELAY * 2).await;
    let sent = tx.send_raw(Message::text("still open")).await;
    assert!(sent.is_ok(), "got {sent:?}");
    let socketeer = rx.reunite(tx).unwrap();
    let closed = timeout(Duration::from_secs(3), socketeer.close()).await;
    assert!(matches!(closed, Ok(Ok(()))), "got {closed:?}");
}

/// A Close sent raw begins this side's close as `close` does: a later close
/// succeeds at once, and a later send, confirmed or not, is refused.
#[tokio::test]
async fn test_raw_close_begins_this_sides_close() {
    let server_address = get_mock_address(support::slow_close_server).await;
    let socketeer: Socketeer<EchoJson> = Socketeer::connect(&format!("ws://{server_address}"))
        .await
        .unwrap();
    let (tx, rx) = socketeer.split();
    tx.send_raw(Message::Close(None)).await.unwrap();
    let closed = tx.close().await;
    assert!(closed.is_ok(), "got {closed:?}");
    let late = tx
        .send_unconfirmed(EchoControlMessage::Message("late".into()))
        .await;
    assert!(
        matches!(
            late,
            Err(Error::Closed {
                reason: CloseReason::Local
            })
        ),
        "got {late:?}"
    );
    assert!(rx.close_reason().is_none(), "the peer has not answered yet");
}

/// A socket failure while this side's Close is still queued behind the
/// failing frames is the connection's end: the stream reports it, and the
/// close fails with it, rather than the Close that never went out.
#[tokio::test]
async fn test_socket_failure_ahead_of_a_queued_close_is_reported() {
    let server_address = get_mock_address(support::reset_after_first_frame).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let (tx, mut rx) = socketeer.split();
    tx.send_raw_unconfirmed(Message::text("first"))
        .await
        .unwrap();
    let big = Message::text("x".repeat(8 << 20));
    for _ in 0..4 {
        tx.send_raw_unconfirmed(big.clone()).await.unwrap();
    }
    let closed = timeout(Duration::from_secs(10), tx.close()).await.unwrap();
    assert!(
        matches!(closed, Err(CloseReason::Socket(_))),
        "got {closed:?}"
    );
    let mut items = Vec::new();
    while let Some(item) = timeout(Duration::from_secs(10), rx.next()).await.unwrap() {
        items.push(item);
    }
    assert!(items.iter().any(Result::is_err), "got {items:?}");
    assert!(
        matches!(rx.close_reason(), Some(CloseReason::Socket(_))),
        "got {:?}",
        rx.close_reason()
    );
}

/// A send that fails during the handshake fails connect as a failed read
/// does, even when the handler swallows it, with that same failure.
#[tokio::test]
async fn test_failed_handshake_send_fails_connect() {
    use std::sync::{Arc, Mutex};

    struct SwallowFailedSend(Arc<Mutex<Option<String>>>);

    impl ConnectionHandler<RawCodec> for SwallowFailedSend {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            // Let the peer's reset land, then send more than it can buffer.
            sleep(Duration::from_millis(100)).await;
            let sent = ctx.send_binary(vec![0u8; 4 << 20]).await;
            *self.0.lock().unwrap() = Some(format!("{sent:?}"));
            Ok(())
        }
    }

    let server_address = get_mock_address(support::reset_after_upgrade).await;
    let outcome = Arc::default();
    let result: Result<Socketeer<RawCodec, SwallowFailedSend>, _> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec::new(),
        SwallowFailedSend(Arc::clone(&outcome)),
    )
    .await;
    let sent = outcome.lock().unwrap().clone().unwrap();
    assert!(
        sent.starts_with("Err(Socket("),
        "precondition: the handshake send fails, got {sent}"
    );
    let Err(Error::Closed { reason }) = result else {
        panic!("connect returned {:?}", result.map(drop));
    };
    assert_eq!(format!("Err({reason:?})"), sent);
}

/// A peer that closes during the handshake gets the closing handshake back,
/// not a dropped connection.
#[tokio::test]
async fn test_handshake_answers_the_peers_close() {
    struct Reads;
    impl ConnectionHandler<RawCodec> for Reads {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            ctx.recv_raw().await?;
            Ok(())
        }
    }
    let (server_address, reply) = support::closing_peer().await;
    let result = Socketeer::<RawCodec, Reads>::connect_with_codec(
        &format!("ws://{server_address}"),
        ConnectOptions::default(),
        RawCodec,
        Reads,
    )
    .await;
    assert!(
        matches!(
            &result,
            Err(Error::Closed {
                reason: CloseReason::Peer { .. }
            })
        ),
        "got {:?}",
        result.map(drop)
    );
    let reply = reply.await.unwrap();
    assert!(
        matches!(reply, Ok(Some(Message::Close(_)))),
        "the peer saw {reply:?} instead of a Close reply"
    );
}

/// A handler that stops waiting on a handshake read, here with its own
/// timeout while the reply to the peer's Close cannot be flushed, still has
/// the peer's Close recorded, so connect fails with it.
#[tokio::test]
async fn test_a_cancelled_handshake_read_keeps_the_peers_close() {
    struct BoundedWait;
    impl ConnectionHandler<RawCodec> for BoundedWait {
        async fn on_connected(
            &mut self,
            ctx: &mut HandshakeContext<'_, RawCodec>,
        ) -> Result<(), Error> {
            // Fill the send buffer, so the reply to the peer's Close stalls.
            while timeout(
                Duration::from_millis(100),
                ctx.send_binary(vec![0u8; 1 << 20]),
            )
            .await
            .is_ok()
            {}
            match timeout(Duration::from_millis(300), ctx.recv_raw()).await {
                Ok(Ok(_)) | Err(_) => Ok(()),
                Ok(Err(reason)) => Err(reason.into()),
            }
        }
    }
    let server_address = get_mock_address(support::close_then_never_read).await;
    let result = timeout(
        Duration::from_secs(5),
        Socketeer::<RawCodec, BoundedWait>::connect_with_codec(
            &format!("ws://{server_address}"),
            ConnectOptions::default(),
            RawCodec,
            BoundedWait,
        ),
    )
    .await
    .expect("connect hung");
    assert!(
        matches!(
            &result,
            Err(Error::Closed {
                reason: CloseReason::Peer { .. }
            })
        ),
        "got {:?}",
        result.map(|socketeer| socketeer.close_reason())
    );
}

/// A connection that ended with a socket failure while a frame was held.
async fn ended_with_held_frame() -> Socketeer<RawCodec, NoopHandler, 1> {
    let server_address = get_mock_address(support::three_frames_then_reset).await;
    let options = ConnectOptions::builder().no_keepalive().build();
    let socketeer: Socketeer<RawCodec, NoopHandler, 1> = Socketeer::connect_with_codec(
        &format!("ws://{server_address}"),
        options,
        RawCodec,
        NoopHandler,
    )
    .await
    .unwrap();
    // frame-0 fills the one-slot buffer, frame-1 is held; then the peer resets.
    sleep(Duration::from_millis(300)).await;
    // Sends until one fails on the reset socket, ending the connection.
    for _ in 0..10 {
        let sent = timeout(
            Duration::from_secs(1),
            socketeer.send_raw(Message::text("x")),
        )
        .await
        .expect("send hung before the end");
        if sent.is_err() {
            assert!(socketeer.close_reason().is_some());
            return socketeer;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("no send failed on the reset socket");
}

/// After a failure ends the connection while a frame is held under
/// backpressure, close returns the failure instead of waiting on the frame.
#[tokio::test]
async fn test_close_after_a_failure_with_a_held_frame_returns() {
    let socketeer = ended_with_held_frame().await;
    let closed = timeout(Duration::from_secs(2), socketeer.close())
        .await
        .expect("close hung after the connection ended");
    assert!(
        matches!(closed, Err(CloseReason::Socket(_))),
        "got {closed:?}"
    );
}

/// A send after that end returns the failure instead of queueing.
#[tokio::test]
async fn test_send_raw_after_a_failure_with_a_held_frame_returns() {
    let socketeer = ended_with_held_frame().await;
    let sent = timeout(
        Duration::from_secs(2),
        socketeer.send_raw(Message::text("late")),
    )
    .await
    .expect("send_raw hung after the connection ended");
    assert!(matches!(sent, Err(CloseReason::Socket(_))), "got {sent:?}");
}

/// A fire-and-forget send after that end is an error, not a silent `Ok`.
#[tokio::test]
async fn test_send_raw_unconfirmed_after_the_end_with_a_held_frame_is_an_error() {
    let socketeer = ended_with_held_frame().await;
    let (tx, _rx) = socketeer.split();
    let sent = timeout(
        Duration::from_secs(2),
        tx.send_raw_unconfirmed(Message::text("late")),
    )
    .await
    .expect("hung");
    assert!(sent.is_err(), "got {sent:?}");
}

/// Reconnecting after that end does not wait on the held frame.
#[tokio::test]
async fn test_reconnect_after_a_failure_with_a_held_frame_returns() {
    let socketeer = ended_with_held_frame().await;
    let _ = timeout(Duration::from_secs(2), socketeer.reconnect())
        .await
        .expect("reconnect hung after the connection failed");
}

/// Contract 4: once this side's Close has gone out, the end is `Local`,
/// whatever ends it. Here the runtime shuts down while the close waits.
#[test]
fn close_out_then_runtime_shutdown_is_local() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server_address = server_runtime.block_on(get_mock_address(support::never_reads));
    let loop_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tx, rx, closed) = loop_runtime.block_on(async {
        let options = ConnectOptions::builder().no_keepalive().build();
        let socketeer: Socketeer<RawCodec> =
            Socketeer::connect_with(&format!("ws://{server_address}"), options)
                .await
                .unwrap();
        let (tx, rx) = socketeer.split();
        let closed = tx.close().await;
        (tx, rx, closed)
    });
    assert!(closed.is_ok(), "close: {closed:?}");
    assert!(tx.close_reason().is_none(), "still waiting for the reply");
    drop(loop_runtime);
    let reason = rx.close_reason();
    assert!(
        matches!(reason, Some(CloseReason::Local)),
        "the Close went out and close() returned Ok, but the end is {reason:?}"
    );
}

/// A frame held under backpressure is still delivered, before the end, when
/// the end is the loop's runtime shutting down.
#[test]
fn test_a_held_frame_survives_a_runtime_shutdown() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server_address = server_runtime.block_on(get_mock_address(support::three_frames));
    let loop_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tx, mut rx) = loop_runtime.block_on(async {
        let options = ConnectOptions::builder().no_keepalive().build();
        let socketeer: Socketeer<RawCodec, NoopHandler, 1> =
            Socketeer::connect_with(&format!("ws://{server_address}"), options)
                .await
                .unwrap();
        // frame-0 fills the one-slot buffer, frame-1 is held.
        sleep(Duration::from_millis(300)).await;
        socketeer.split()
    });
    drop(loop_runtime);
    let other = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (got, end) = other.block_on(async {
        let mut got = Vec::new();
        let end = loop {
            match timeout(Duration::from_secs(2), rx.next_raw_message())
                .await
                .expect("hung")
            {
                Ok(Message::Text(text)) => got.push(text.to_string()),
                Ok(other) => panic!("unexpected {other:?}"),
                Err(error) => break error,
            }
        };
        (got, end)
    });
    drop(tx);
    assert!(matches!(end, CloseReason::Dropped), "{end:?}");
    assert_eq!(got, ["frame-0", "frame-1"], "the held frame was lost");
}

/// Contracts 1 and 2: the reason is recorded before any channel closes, and
/// every method returns it. A confirmed send that the loop is writing when its
/// runtime shuts down must see `Dropped` (and `close_reason()` must already be
/// set when the send returns). The window is
/// narrow, so this tries several times.
#[test]
fn test_a_send_in_flight_at_runtime_shutdown_reports_the_recorded_reason() {
    use std::future::Future;
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    for attempt in 0..25 {
        // The mock server serves one connection at a time: one per attempt.
        let server_address = server_runtime.block_on(get_mock_address(support::never_reads));
        let loop_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = loop_runtime.block_on(async {
            let options = ConnectOptions::builder().no_keepalive().build();
            let socketeer: Socketeer<RawCodec> =
                Socketeer::connect_with(&format!("ws://{server_address}"), options)
                    .await
                    .unwrap();
            socketeer.split()
        });
        // A confirmed send awaited on another thread. The peer never reads,
        // so the loop is still inside the socket write when it is dropped.
        let sender = tx.clone();
        let waiter = std::thread::spawn(move || {
            let mut send =
                std::pin::pin!(sender.send_raw(Message::Binary(vec![0u8; 64 << 20].into())));
            // Spin rather than park (`block_on`): a parked thread wakes too
            // late to see the window this test is after.
            let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
            loop {
                if let std::task::Poll::Ready(result) = send.as_mut().poll(&mut cx) {
                    break (result, sender.close_reason());
                }
            }
        });
        loop_runtime.block_on(async { sleep(Duration::from_millis(50)).await });
        drop(loop_runtime);
        let (sent, seen) = waiter.join().unwrap();
        let recorded = rx.close_reason();
        assert!(
            matches!(recorded, Some(CloseReason::Dropped)),
            "recorded {recorded:?}"
        );
        assert!(
            seen.is_some() && matches!(sent, Err(CloseReason::Dropped)),
            "attempt {attempt}: the send returned {sent:?} while close_reason() was {seen:?}; \
             the recorded reason is {recorded:?}"
        );
    }
}

/// A live peer on its own OS thread, so it keeps reading while the client's
/// runtime is blocked: it reads every frame as fast as it can, answers each
/// Ping with a Pong, and sends nothing else.
fn fast_reader_that_pongs() -> String {
    use tokio_tungstenite::tungstenite::{self, protocol::WebSocketConfig};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let config = WebSocketConfig::default()
            .max_frame_size(None)
            .max_message_size(None);
        let mut ws = tungstenite::accept_with_config(tcp, Some(config)).unwrap();
        while ws.read().is_ok() {}
    });
    format!("ws://{address}")
}

/// A live peer on its own OS thread that takes an upload steadily, 64 KiB
/// every 10 ms, and sends nothing.
fn slow_steady_reader() -> String {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut ws = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let tcp = ws.get_mut();
        let mut buf = vec![0u8; 64 << 10];
        while matches!(tcp.read(&mut buf), Ok(read) if read > 0) {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    format!("ws://{address}")
}

/// A peer's Ping is answered with a Pong echoing its payload, as RFC 6455
/// requires.
#[tokio::test]
async fn test_ping_answered_with_an_echo() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (answered, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut ws = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        ws.send(Message::Ping(Bytes::from_static(b"are you there")))
            .unwrap();
        while let Ok(frame) = ws.read() {
            if let Message::Pong(payload) = frame {
                answered.send(payload).unwrap();
                break;
            }
        }
    });
    let options = ConnectOptions::builder().no_keepalive().build();
    let _socketeer: Socketeer<RawCodec> =
        Socketeer::connect_with(&format!("ws://{address}"), options)
            .await
            .unwrap();
    let payload = tokio::task::spawn_blocking(move || answer.recv_timeout(Duration::from_secs(2)))
        .await
        .unwrap();
    assert_eq!(payload.unwrap(), Bytes::from_static(b"are you there"));
}

const UPLOAD_BYTES: usize = 8 << 20;

/// Uploads one large frame to the peer at `url`, blocking the runtime for
/// `stall` while it is in flight, then checks that the upload succeeds and
/// the peer is kept.
async fn upload_keeps_the_peer(url: &str, stall: Duration) {
    let socketeer: Socketeer<RawCodec> = Socketeer::connect_with(url, deadline_options())
        .await
        .unwrap();
    let (tx, mut rx) = socketeer.split();
    let upload = tokio::spawn({
        let tx = tx.clone();
        async move { tx.send_raw(Message::binary(vec![0u8; UPLOAD_BYTES])).await }
    });
    sleep(Duration::from_millis(5)).await;
    std::thread::sleep(stall);
    let upload = timeout(Duration::from_secs(5), upload)
        .await
        .unwrap()
        .unwrap();
    assert!(upload.is_ok(), "upload: {upload:?}");
    let next = timeout(KEEPALIVE_TIMEOUT * 4, rx.next_raw_message()).await;
    assert!(
        next.is_err(),
        "a live peer that answers pings was ended: {next:?}"
    );
}

#[tokio::test]
async fn test_upload_to_a_live_peer_keeps_it() {
    upload_keeps_the_peer(&fast_reader_that_pongs(), Duration::ZERO).await;
}

/// A runtime stall past one interval plus the timeout while an upload is in
/// flight: the live peer took the bytes meanwhile, so it is kept.
#[tokio::test]
async fn test_stall_during_an_upload_keeps_a_live_peer() {
    upload_keeps_the_peer(
        &fast_reader_that_pongs(),
        (KEEPALIVE + KEEPALIVE_TIMEOUT) * 2,
    )
    .await;
}

/// One frame that takes several times one interval plus the timeout to
/// send, to a peer taking it steadily: the peer is heard as it takes the
/// bytes. The frame is far larger than loopback's socket buffers.
#[tokio::test]
async fn test_slow_upload_to_a_live_peer_completes() {
    const INTERVAL: Duration = Duration::from_millis(100);
    const TIMEOUT: Duration = Duration::from_millis(300);
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(INTERVAL).timeout(TIMEOUT))
        .build();
    let socketeer: Socketeer<RawCodec> = Socketeer::connect_with(&slow_steady_reader(), options)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let upload = socketeer
        .send_raw(Message::binary(vec![0u8; 16 << 20]))
        .await;
    let took = started.elapsed();
    assert!(upload.is_ok(), "upload after {took:?}: {upload:?}");
    assert!(
        took > (INTERVAL + TIMEOUT) * 2,
        "the upload took only {took:?}"
    );
}

/// The largest `Duration` that can be added to `now` without overflowing.
fn headroom(now: std::time::Instant) -> Duration {
    let (mut lo, mut hi) = (Duration::ZERO, Duration::MAX);
    while lo < hi {
        let mid = hi.saturating_sub(hi.abs_diff(lo) / 2);
        if now.checked_add(mid).is_some() {
            lo = mid;
        } else {
            hi = mid.saturating_sub(Duration::from_nanos(1));
        }
    }
    lo
}

/// An interval whose deadline is representable but within tokio's timer
/// rounding of the largest `Instant` never falls due, like one too large to
/// represent. Each echoed frame moves the deadline, sweeping it through that
/// last millisecond.
#[tokio::test]
async fn test_keepalive_interval_at_the_end_of_time_never_falls_due() {
    let server_address = get_mock_address(echo_server).await;
    let interval = headroom(std::time::Instant::now())
        .checked_sub(Duration::from_millis(200))
        .unwrap();
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(interval))
        .build();
    let mut socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let started = std::time::Instant::now();
    let mut round_trips = 0u32;
    while started.elapsed() < Duration::from_secs(1) {
        let message = EchoControlMessage::Message(format!("m{round_trips}"));
        let sent = socketeer.send(message.clone()).await;
        assert!(sent.is_ok(), "after {round_trips} round trips: {sent:?}");
        let echoed = timeout(Duration::from_secs(2), socketeer.next_message())
            .await
            .expect("no echo");
        assert!(
            matches!(&echoed, Ok(m) if *m == message),
            "after {round_trips} round trips: {echoed:?}"
        );
        round_trips += 1;
    }
}

/// A Close read while a write blocks ends the connection as the peer's even
/// when the peer then resets, failing that write.
#[tokio::test]
async fn test_close_read_while_write_blocks_is_peer_when_the_write_fails() {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    let server_address = get_mock_address(support::close_then_reset_while_unread).await;
    // A deadline far beyond the test, so only the peer can end the connection.
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(Duration::from_secs(5)).timeout(Duration::from_secs(5)))
        .build();
    let socketeer: Socketeer<EchoJson> =
        Socketeer::connect_with(&format!("ws://{server_address}"), options)
            .await
            .unwrap();
    let (tx, mut rx) = socketeer.split();
    let sender = flood(tx);
    let received = timeout(
        support::CLOSE_WHILE_FLOODED_DELAY + Duration::from_secs(3),
        rx.next_message(),
    )
    .await
    .expect("the connection must end once the peer resets");
    let reason = timeout(Duration::from_secs(1), sender)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&reason, CloseReason::Peer { frame: Some(frame), .. } if frame.code == CloseCode::Away),
        "reason {reason:?}; receive got {received:?}"
    );
}

/// A peer still sending one message as continuation frames is heard: the
/// message takes longer than interval + timeout to arrive, and arrives whole.
#[tokio::test]
async fn test_keepalive_timeout_kept_by_continuation_frames() {
    let server_address = get_mock_address(support::slow_fragments).await;
    let mut socketeer: Socketeer<RawCodec> = connect_with_deadline(server_address).await;
    let received = timeout(DETECTION_BUDGET * 4, socketeer.next_message())
        .await
        .expect("the message must arrive");
    let expected = format!("a{}", "b".repeat(support::SLOW_PIECES));
    assert!(
        matches!(&received, Ok(Message::Text(text)) if text.as_str() == expected),
        "got {received:?}"
    );
}

/// A peer whose one frame is still arriving, a byte at a time, is heard: the
/// frame takes longer than interval + timeout to arrive, and arrives whole.
#[tokio::test]
async fn test_keepalive_timeout_kept_by_a_frame_still_arriving() {
    let server_address = get_mock_address(support::slow_frame).await;
    let mut socketeer: Socketeer<RawCodec> = connect_with_deadline(server_address).await;
    let received = timeout(DETECTION_BUDGET * 4, socketeer.next_message())
        .await
        .expect("the frame must arrive");
    let expected = "b".repeat(support::SLOW_PIECES);
    assert!(
        matches!(&received, Ok(Message::Text(text)) if text.as_str() == expected),
        "got {received:?}"
    );
}

/// Contracts 2 and 4: bytes of a frame that reached the socket before the
/// deadline, while the runtime could not run the loop, keep the connection,
/// and the frame they begin is delivered. From an instant taken once every
/// connection is open (each opened up to 300 ms before it): each keepalive
/// goes out by 400 ms, each deadline falls between 500 and 800 ms, the frame
/// starts at 500 ms, and the runtime is blocked from 450 to 1100 ms, so it
/// resumes with the deadline and part of the frame both ready, and `select!`
/// picks one at random. Hence thirty connections.
#[tokio::test]
async fn test_keepalive_timeout_kept_by_bytes_waiting_at_the_deadline() {
    const INTERVAL: Duration = Duration::from_millis(400);
    let options = || {
        ConnectOptions::builder()
            .keepalive(Keepalive::every(INTERVAL).timeout(INTERVAL))
            .build()
    };
    let opened = std::time::Instant::now();
    let mut connections = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..30 {
        let (url, peer) = support::frame_split_across_a_stall();
        let socketeer: Socketeer<RawCodec> =
            Socketeer::connect_with(&url, options()).await.unwrap();
        connections.push(socketeer);
        peers.push(peer);
    }
    let epoch = std::time::Instant::now();
    assert!(
        epoch - opened < Duration::from_millis(300),
        "opening the connections took {:?}",
        epoch - opened
    );
    for peer in &peers {
        peer.send(epoch).unwrap();
    }
    let since_epoch =
        |at: Duration| (epoch + at).saturating_duration_since(std::time::Instant::now());
    sleep(since_epoch(Duration::from_millis(450))).await;
    std::thread::sleep(since_epoch(Duration::from_millis(1100)));
    let results = futures::future::join_all(
        connections
            .iter_mut()
            .map(|socketeer| timeout(Duration::from_secs(1), socketeer.next_raw_message())),
    )
    .await;
    for (i, result) in results.into_iter().enumerate() {
        assert!(
            matches!(&result, Ok(Ok(Message::Binary(bytes))) if bytes.len() == support::SPLIT_FRAME_LENGTH),
            "connection {i}: got {result:?}"
        );
    }
}

/// Contract 1 with contract 2: a keepalive goes out one interval after the
/// peer was last heard, and any bytes of a frame count as hearing it. A peer
/// whose one frame arrives a byte every 20 ms, well inside a 100 ms interval,
/// is heard throughout, so no keepalive is owed while the frame arrives.
#[tokio::test]
async fn test_no_keepalive_while_a_frame_arrives_faster_than_the_interval() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const INTERVAL: Duration = Duration::from_millis(100);
    const BYTE_EVERY: Duration = Duration::from_millis(20);
    const LENGTH: u8 = 40;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<usize>();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(tokio_tungstenite::MaybeTlsStream::Plain(tcp))
            .await
            .unwrap();
        let mut tcp = support::into_tcp(ws);
        // Each byte goes out as written, not batched by Nagle's algorithm.
        tcp.set_nodelay(true).unwrap();
        tcp.write_all(&[0x81, LENGTH]).await.unwrap();
        for _ in 0..LENGTH {
            sleep(BYTE_EVERY).await;
            tcp.write_all(b"b").await.unwrap();
        }
        // Bytes the client sent while the frame was arriving, left unread
        // until now. It sends only keepalives, each an empty masked Ping of
        // 6 bytes.
        let mut buf = [0u8; 1024];
        let sent = timeout(Duration::from_millis(20), tcp.read(&mut buf))
            .await
            .map_or(0, Result::unwrap);
        let _ = done_tx.send(sent);
        sleep(Duration::from_secs(2)).await;
    });
    let options = ConnectOptions::builder()
        .keepalive(Keepalive::every(INTERVAL))
        .build();
    let mut socketeer: Socketeer<RawCodec> =
        Socketeer::connect_with(&format!("ws://{address}"), options)
            .await
            .unwrap();
    let received = timeout(Duration::from_secs(5), socketeer.next_raw_message())
        .await
        .expect("the frame must arrive");
    assert!(
        matches!(&received, Ok(Message::Text(t)) if t.len() == usize::from(LENGTH)),
        "got {received:?}"
    );
    let sent = done_rx.await.unwrap();
    assert_eq!(
        sent / 6,
        0,
        "{} keepalives went out while the peer was heard every {BYTE_EVERY:?} \
         (interval {INTERVAL:?})",
        sent / 6
    );
}

/// A peer that never reads and, part-way through the silence, half-closes its
/// side (TCP FIN, no bytes). The end of stream is not the peer heard
/// (contract 2: a frame or bytes of one), so a peer last heard at the upgrade
/// must be ended by about upgrade + interval + timeout (contract 3; contract
/// 6: an ending read during a blocked write is handled when "the deadline
/// fires").
#[tokio::test]
async fn test_end_of_stream_during_a_blocked_write_keeps_the_deadline() {
    use tokio::io::AsyncWriteExt;
    const FIN_AFTER: Duration = Duration::from_millis(180);
    let server_address = get_mock_address(|ws| async move {
        let mut tcp = support::into_tcp(ws);
        sleep(FIN_AFTER).await;
        let _ = tcp.shutdown().await;
        sleep(Duration::from_secs(5)).await;
        Ok(true)
    })
    .await;
    let started = std::time::Instant::now();
    let socketeer: Socketeer<EchoJson> = connect_with_deadline(server_address).await;
    let received = read_while_flooding(socketeer, Duration::from_secs(3)).await;
    let elapsed = started.elapsed();
    assert!(received.is_err(), "got {received:?}");
    // Tighter than `DETECTION_BUDGET`: a deadline the FIN moved would end it
    // only at FIN_AFTER + interval + timeout.
    let bound = KEEPALIVE + KEEPALIVE_TIMEOUT + Duration::from_millis(100);
    assert!(
        elapsed <= bound,
        "silent peer last heard at the upgrade ended after {elapsed:?} (> {bound:?}): {received:?}"
    );
}
