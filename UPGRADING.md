# Upgrading

## From 0.5 to 0.6

0.6 says why a connection ended, bounds every close, can end a silent
connection with a keepalive timeout, and gives each kind of call an error that
holds only what it can return. Most code needs the renames below and new match
arms; the compiler finds every site.

### Requirements

- Rust 1.88 or later, and tokio 1.44 or later.
- tokio-tungstenite 0.30. The re-exported `Message`, `tungstenite` and `http`
  are that version's.
- `serde_json` and, with the `msgpack` feature, `rmp-serde` are now public
  dependencies, re-exported as `socketeer::serde_json` and
  `socketeer::rmp_serde`.
- `WebSocketStreamType` is exported only with the `mocking` feature.

### Renamed methods and options

| 0.5 | 0.6 |
|-----|-----|
| `socketeer.close_connection()` | `socketeer.close()` |
| `.keepalive_interval(Some(d))` | `.keepalive(Keepalive::every(d))` |
| `.keepalive_interval(None)` | `.no_keepalive()` |
| `.custom_keepalive_message(Some(Message::Text(t)))` | `.keepalive(Keepalive::every(d).message(DataMessage::text(t).into()))` |
| `ctx.send_text(text)` | `ctx.send_raw(Message::text(text))` |
| `ctx.send_binary(bytes)` | `ctx.send_raw(Message::binary(bytes))` |
| `ConnectionHandler::on_disconnected(&mut self)` | `ConnectionHandler::on_reconnecting(&mut self, reason: CloseReason)` |

A keepalive can now also end a connection that has gone silent:
`Keepalive::every(d).timeout(t)` ends it with `CloseReason::KeepaliveTimeout`
when nothing is heard from the peer for `t`.

`Keepalive::every` panics on a zero interval, which 0.5's
`keepalive_interval(Some(Duration::ZERO))` accepted and used to send
keepalives back to back; pass a non-zero interval.

### Errors

`Error` is now what connecting and the handshake return, and what the other
errors convert into with `?`. Each call returns an error of its own:

| Call | 0.5 | 0.6 |
|------|-----|-----|
| `send`, `send_unconfirmed`, `HandshakeContext::send` | `Error` | `SendError` (`Closed`, `Closing`, `Encode`) |
| `next_message`, `HandshakeContext::recv`, `recv_text`, the `Stream` items | `Error` | `RecvError` (`Closed`, `Decode`) |
| `send_raw`, `send_raw_unconfirmed` | `Error` | `SendRawError` (`Closed`, `Closing`) |
| `next_raw_message`, `HandshakeContext::recv_raw`, `HandshakeContext::send_text`/`send_binary` (now `send_raw`) | `Error` | `CloseReason` |
| `close` (`close_connection` on `Socketeer`) | `Error` | `CloseReason`; `close_with` is new and returns the same |

`Error`'s variants changed:

| 0.5 | 0.6 |
|-----|-----|
| `Error::WebsocketClosed` | `Error::Closed { reason }`, with the `CloseReason` |
| `Error::SocketeerDroppedWithoutClosing` | `CloseReason::Dropped` |
| `Error::WebsocketError(e)` | `Error::Connect(e)`, for connecting only; there is no `From<tungstenite::Error>` |
| `Error::Codec(e)` | `Error::Encode(EncodeError)` or `Error::Decode(DecodeError)` |
| `Error::UnexpectedMessageType(m)` | `DecodeError::UnexpectedMessage(m)` |

`Error::Closing` is new, for a send refused with `Closing` and converted with
`?`.

`CloseReason` says why the connection ended: `Local { reply }` (the peer
answered this side's Close), `CloseUnanswered { sent }`, `Peer { frame }`,
`KeepaliveTimeout`, `Socket(e)` or `Dropped`. Every handle and every error
reports the same reason through `close_reason()`. `CloseReason` and its
struct-like variants are `#[non_exhaustive]`, so match them as
`CloseReason::Local { .. }`.

### Messages and codecs

Raw receives return a `DataMessage` (`Text` or `Binary`) instead of a
`Message`, since control frames are never handed over:

```rust
match socketeer.next_raw_message().await? {
    DataMessage::Text(text) => { /* ... */ }
    DataMessage::Binary(bytes) => { /* ... */ }
}
```

`Message::from(data)` turns one back into a `Message`, and
`DataMessage::text(..)` and `DataMessage::binary(..)` build one.

A custom `Codec` changes in two signatures and its error:

```rust
// 0.5
fn encode(&self, value: &Self::Tx) -> Result<Message, Error>;
fn decode(&self, frame: &Message) -> Result<Self::Rx, Error>;

// 0.6
fn encode(&self, value: &Self::Tx) -> Result<DataMessage, EncodeError>;
fn decode(&self, message: DataMessage) -> Result<Self::Rx, DecodeError>;
```

`Error::Codec(Box::new(e))` becomes `EncodeError::Custom(Box::new(e))` or
`DecodeError::Custom(Box::new(e))`. `decode` takes the message by value, so
a codec can keep its payload without copying.

`RawCodec`'s `Tx` and `Rx` are `DataMessage`. A Ping or Close it used to
send through `send` goes through `send_raw` instead.

### Connection handlers

`ConnectionHandler::on_disconnected` is now `on_reconnecting`, and takes
the old connection's `CloseReason`:

```rust
// 0.5
async fn on_disconnected(&mut self) { /* ... */ }

// 0.6
async fn on_reconnecting(&mut self, reason: CloseReason) { /* ... */ }
```

It runs once `reconnect` has closed the old connection, before connecting
again, rather than before the close. As in 0.5, only `reconnect` calls it:
a connection that ends on its own does not.

`connect` fails with the connection's end if the handshake ended it, even
when `on_connected` returned `Ok`. `HandshakeContext::recv_raw` returns the
peer's Close as `Err(CloseReason::Peer { .. })`.

### Behaviour

- `close` waits for the peer's answer within a bound: the keepalive timeout
  when there is one, otherwise at least `CLOSE_REPLY_TIMEOUT` (5 s). A close
  the peer never answers returns `Err(CloseReason::CloseUnanswered { .. })`.
  In 0.5 it failed with `Error::WebsocketError(Protocol(SendAfterClosing))`
  when the next keepalive was due, and without keepalives it waited
  forever.
- Once any handle has begun closing, every send is refused with `Closing`
  instead of reaching the socket.
- Every `SocketeerTx::close` returns when the connection ends, whichever
  clone began it.
- `reconnect` closes the old connection as `close` does and waits for it to
  end before connecting again.
- The Pong to a peer's Ping carries the Ping's payload.
- `to_string()` on `Error::Closed`, `Error::Connect` and `CloseReason::Socket`
  no longer includes the underlying error; use `source()`.
