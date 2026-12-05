//! Codec abstraction for serializing outgoing messages and deserializing incoming
//! messages on a [`crate::Socketeer`] connection.
//!
//! A [`Codec`] owns the `Tx` and `Rx` types for a connection and decides how each
//! is mapped to a WebSocket [`Message`]. This lets a single connection use different
//! framing on the send and receive sides — useful for protocols like Interactive
//! Brokers' Client Portal stream, which sends prefixed text strings (`smd+...`) but
//! receives JSON.
//!
//! Three stock codecs are provided:
//!
//! - [`JsonCodec`] — `serde_json`, sends as `Message::Text`. Decodes Text or Binary.
//! - [`MsgPackCodec`] — `rmp-serde`, sends as `Message::Binary`. Behind the
//!   `msgpack` cargo feature.
//! - [`RawCodec`] — `Tx = Message`, `Rx = DataMessage`, no transformation. Useful when you want
//!   the typed [`crate::Socketeer::send`] / [`crate::Socketeer::next_message`]
//!   path but don't want any (de)serialization.
//!
//! Custom codecs implement the [`Codec`] trait directly.

use std::marker::PhantomData;

use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

/// A complete WebSocket data message: what the connection delivers, raw from
/// [`crate::Socketeer::next_raw_message`],
/// [`crate::SocketeerRx::next_raw_message`] and
/// [`crate::HandshakeContext::recv_raw`], or to [`Codec::decode`]. The
/// connection handles the control frames (Ping, Pong, Close) itself: they are
/// never returned raw or handed to a codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataMessage {
    /// A Text message.
    Text(Utf8Bytes),
    /// A Binary message.
    Binary(Bytes),
}

impl DataMessage {
    /// A Text message, as [`Message::text`] builds one.
    #[must_use]
    pub fn text(text: impl Into<Utf8Bytes>) -> Self {
        Self::Text(text.into())
    }

    /// A Binary message, as [`Message::binary`] builds one.
    #[must_use]
    pub fn binary(bytes: impl Into<Bytes>) -> Self {
        Self::Binary(bytes.into())
    }

    /// The payload's length in bytes, Text or Binary alike.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Binary(bytes) => bytes.len(),
        }
    }

    /// Whether the payload is empty, Text or Binary alike.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The payload as bytes, Text or Binary alike (a Text payload is its
    /// UTF-8 encoding), without copying.
    #[must_use]
    pub fn into_bytes(self) -> Bytes {
        match self {
            Self::Text(text) => text.into(),
            Self::Binary(bytes) => bytes,
        }
    }

    /// The message's kind, for error messages.
    fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "Text",
            Self::Binary(_) => "Binary",
        }
    }
}

/// Why a [`Codec`] could not encode a value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EncodeError {
    /// The value did not encode as JSON, as from [`JsonCodec`].
    #[error("failed to encode a value as JSON")]
    Json(#[source] serde_json::Error),
    /// The value did not encode as `MessagePack`, as from [`MsgPackCodec`].
    #[cfg(feature = "msgpack")]
    #[error("failed to encode a value as MessagePack")]
    MsgPack(#[source] rmp_serde::encode::Error),
    /// The value did not encode, for a reason of the codec's own type: how a
    /// custom codec reports an error none of the other variants carries.
    #[error("failed to encode a value")]
    Custom(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Why a [`Codec`] could not decode a [`DataMessage`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DecodeError {
    /// The message's payload did not parse as JSON, as from [`JsonCodec`].
    #[error("failed to decode a JSON message")]
    Json(#[source] serde_json::Error),
    /// The message's payload did not parse as `MessagePack`, as from
    /// [`MsgPackCodec`].
    #[cfg(feature = "msgpack")]
    #[error("failed to decode a MessagePack message")]
    MsgPack(#[source] rmp_serde::decode::Error),
    /// The message's payload did not decode, for a reason of the codec's own
    /// type: how a custom codec reports an error none of the other variants
    /// carries.
    #[error("failed to decode a message")]
    Custom(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A message of a kind this receiver does not take, handed back: Text to
    /// a codec that decodes only Binary, say, or Binary to
    /// [`HandshakeContext::recv_text`](crate::HandshakeContext::recv_text).
    #[error("unexpected {} message", .0.kind())]
    UnexpectedMessage(DataMessage),
}

impl From<DataMessage> for Message {
    fn from(message: DataMessage) -> Self {
        match message {
            DataMessage::Text(text) => Self::Text(text),
            DataMessage::Binary(bytes) => Self::Binary(bytes),
        }
    }
}

/// A [`Message::Text`] or [`Message::Binary`] converts to the same
/// [`DataMessage`]. Anything else is handed back as the error: a control
/// frame ([`Message::Ping`], [`Message::Pong`], [`Message::Close`]) or a raw
/// [`Message::Frame`], whatever its opcode.
impl TryFrom<Message> for DataMessage {
    type Error = Message;

    fn try_from(message: Message) -> Result<Self, Self::Error> {
        match message {
            Message::Text(text) => Ok(Self::Text(text)),
            Message::Binary(bytes) => Ok(Self::Binary(bytes)),
            control => Err(control),
        }
    }
}

/// Encodes outgoing values into WebSocket messages and decodes incoming messages
/// into typed values.
///
/// The `Tx` and `Rx` associated types are the values surfaced to users via
/// [`crate::Socketeer::send`] and [`crate::Socketeer::next_message`]. A codec is
/// free to use the same type on both sides (most common) or to use different
/// types when a protocol's send and receive shapes differ.
///
/// # Examples
///
/// A custom codec reports a payload it cannot parse as
/// [`DecodeError::Custom`], boxing its own error with `into`, and hands a
/// message of a kind it does not take back whole as
/// [`DecodeError::UnexpectedMessage`]; `decode` takes the message by value so
/// that needs no clone.
///
/// ```
/// use socketeer::{Codec, DataMessage, DecodeError, EncodeError, Message};
///
/// /// Counters sent and received as decimal Text.
/// struct Counter;
///
/// impl Codec for Counter {
///     type Tx = u64;
///     type Rx = u64;
///
///     fn encode(&self, value: &u64) -> Result<Message, EncodeError> {
///         Ok(Message::text(value.to_string()))
///     }
///
///     fn decode(&self, message: DataMessage) -> Result<u64, DecodeError> {
///         match message {
///             DataMessage::Text(text) => {
///                 text.parse::<u64>().map_err(|e| DecodeError::Custom(e.into()))
///             }
///             binary @ DataMessage::Binary(_) => Err(DecodeError::UnexpectedMessage(binary)),
///         }
///     }
/// }
///
/// assert_eq!(Counter.decode(DataMessage::Text("42".into())).unwrap(), 42);
/// assert!(matches!(
///     Counter.decode(DataMessage::Text("x".into())),
///     Err(DecodeError::Custom(_))
/// ));
/// assert!(matches!(
///     Counter.decode(DataMessage::Binary(vec![1].into())),
///     Err(DecodeError::UnexpectedMessage(DataMessage::Binary(_)))
/// ));
/// ```
pub trait Codec: Send + Sync + 'static {
    /// The type accepted by [`crate::Socketeer::send`].
    type Tx;
    /// The type returned by [`crate::Socketeer::next_message`].
    type Rx;

    /// Encode a value of [`Self::Tx`] into a WebSocket [`Message`].
    /// # Errors
    /// - An [`EncodeError`] if the value cannot be encoded: the stock codecs
    ///   return their own variant (such as [`EncodeError::Json`]); a custom
    ///   codec returns whichever fits, [`EncodeError::Custom`] for an error of
    ///   its own type. [`RawCodec`] never fails.
    fn encode(&self, value: &Self::Tx) -> Result<Message, EncodeError>;

    /// Decode a [`DataMessage`] into a value of [`Self::Rx`].
    /// # Errors
    /// - A [`DecodeError`] if the message cannot be decoded: the stock codecs
    ///   return their own variant (such as [`DecodeError::Json`]) for a
    ///   payload that does not deserialize, and
    ///   [`DecodeError::UnexpectedMessage`] for a kind of message they do not
    ///   decode; a custom codec returns whichever fits,
    ///   [`DecodeError::Custom`] for an error of its own type. [`RawCodec`]
    ///   never fails.
    fn decode(&self, message: DataMessage) -> Result<Self::Rx, DecodeError>;
}

/// JSON codec backed by `serde_json`.
///
/// Encodes outgoing values as [`Message::Text`]. Decodes incoming
/// [`DataMessage::Text`] and, for compatibility with servers that send JSON in
/// binary frames, also [`DataMessage::Binary`].
pub struct JsonCodec<Rx, Tx>(PhantomData<fn() -> (Rx, Tx)>);

impl<Rx, Tx> JsonCodec<Rx, Tx> {
    /// Construct a new [`JsonCodec`].
    #[must_use]
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<Rx, Tx> Default for JsonCodec<Rx, Tx> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Rx, Tx> std::fmt::Debug for JsonCodec<Rx, Tx> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JsonCodec")
    }
}

impl<Rx, Tx> Clone for JsonCodec<Rx, Tx> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Rx, Tx> Copy for JsonCodec<Rx, Tx> {}

impl<Rx, Tx> Codec for JsonCodec<Rx, Tx>
where
    Rx: DeserializeOwned + Send + 'static,
    Tx: Serialize + Send + 'static,
{
    type Tx = Tx;
    type Rx = Rx;

    fn encode(&self, value: &Self::Tx) -> Result<Message, EncodeError> {
        let text = serde_json::to_string(value).map_err(EncodeError::Json)?;
        Ok(Message::Text(text.into()))
    }

    fn decode(&self, message: DataMessage) -> Result<Self::Rx, DecodeError> {
        serde_json::from_slice(&message.into_bytes()).map_err(DecodeError::Json)
    }
}

/// `MessagePack` codec backed by `rmp-serde`.
///
/// Encodes outgoing values as [`Message::Binary`]. Decodes only
/// [`DataMessage::Binary`]; a [`DataMessage::Text`] comes back as
/// [`DecodeError::UnexpectedMessage`].
#[cfg(feature = "msgpack")]
pub struct MsgPackCodec<Rx, Tx>(PhantomData<fn() -> (Rx, Tx)>);

#[cfg(feature = "msgpack")]
impl<Rx, Tx> MsgPackCodec<Rx, Tx> {
    /// Construct a new [`MsgPackCodec`].
    #[must_use]
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

#[cfg(feature = "msgpack")]
impl<Rx, Tx> Default for MsgPackCodec<Rx, Tx> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "msgpack")]
impl<Rx, Tx> std::fmt::Debug for MsgPackCodec<Rx, Tx> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MsgPackCodec")
    }
}

#[cfg(feature = "msgpack")]
impl<Rx, Tx> Clone for MsgPackCodec<Rx, Tx> {
    fn clone(&self) -> Self {
        *self
    }
}

#[cfg(feature = "msgpack")]
impl<Rx, Tx> Copy for MsgPackCodec<Rx, Tx> {}

#[cfg(feature = "msgpack")]
impl<Rx, Tx> Codec for MsgPackCodec<Rx, Tx>
where
    Rx: DeserializeOwned + Send + 'static,
    Tx: Serialize + Send + 'static,
{
    type Tx = Tx;
    type Rx = Rx;

    fn encode(&self, value: &Self::Tx) -> Result<Message, EncodeError> {
        let bytes = rmp_serde::to_vec_named(value).map_err(EncodeError::MsgPack)?;
        Ok(Message::Binary(bytes.into()))
    }

    fn decode(&self, message: DataMessage) -> Result<Self::Rx, DecodeError> {
        match message {
            DataMessage::Binary(bytes) => {
                rmp_serde::from_slice(&bytes).map_err(DecodeError::MsgPack)
            }
            text @ DataMessage::Text(_) => Err(DecodeError::UnexpectedMessage(text)),
        }
    }
}

/// Identity codec — `Tx` is [`Message`] and `Rx` is [`DataMessage`], no
/// (de)serialization.
///
/// Useful when you want to drive the typed [`crate::Socketeer::send`] /
/// [`crate::Socketeer::next_message`] API without any encoding step, e.g. for
/// protocols where you assemble frame bodies by hand.
#[derive(Debug, Default, Clone, Copy)]
pub struct RawCodec;

impl RawCodec {
    /// Construct a new [`RawCodec`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Codec for RawCodec {
    type Tx = Message;
    type Rx = DataMessage;

    fn encode(&self, value: &Self::Tx) -> Result<Message, EncodeError> {
        Ok(value.clone())
    }

    fn decode(&self, message: DataMessage) -> Result<Self::Rx, DecodeError> {
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct TestMsg {
        id: u32,
        name: String,
    }

    #[test]
    fn data_message_constructors_build_each_kind() {
        assert_eq!(
            DataMessage::text("hi"),
            DataMessage::Text(Utf8Bytes::from_static("hi"))
        );
        assert_eq!(
            DataMessage::text(String::from("hi")),
            DataMessage::Text(Utf8Bytes::from_static("hi"))
        );
        assert_eq!(
            DataMessage::binary(vec![1u8, 2]),
            DataMessage::Binary(Bytes::from_static(&[1, 2]))
        );
    }

    fn sample() -> TestMsg {
        TestMsg {
            id: 42,
            name: "hello".into(),
        }
    }

    #[test]
    fn json_codec_encodes_to_text() {
        let codec: JsonCodec<TestMsg, TestMsg> = JsonCodec::new();
        let frame = codec.encode(&sample()).unwrap();
        let Message::Text(text) = frame else {
            panic!("expected Text frame, got {frame:?}");
        };
        assert!(text.contains("\"id\":42"));
        assert!(text.contains("\"name\":\"hello\""));
    }

    #[test]
    fn json_codec_round_trips_text() {
        let codec: JsonCodec<TestMsg, TestMsg> = JsonCodec::new();
        let frame = codec.encode(&sample()).unwrap();
        assert_eq!(codec.decode(data(frame)).unwrap(), sample());
    }

    #[test]
    fn json_codec_decodes_binary_for_back_compat() {
        // Some servers (e.g. legacy Socketeer behavior) ship JSON inside Binary frames.
        let codec: JsonCodec<TestMsg, TestMsg> = JsonCodec::new();
        let bytes = serde_json::to_vec(&sample()).unwrap();
        let decoded = codec.decode(DataMessage::Binary(bytes.into())).unwrap();
        assert_eq!(decoded, sample());
    }

    #[test]
    fn json_codec_surfaces_decode_failure_as_json() {
        let codec: JsonCodec<TestMsg, TestMsg> = JsonCodec::new();
        let result = codec.decode(DataMessage::Text("not json".into()));
        assert!(matches!(result.unwrap_err(), DecodeError::Json(_)));
    }

    #[test]
    fn json_codec_surfaces_encode_failure_as_json() {
        let codec: JsonCodec<(), std::collections::HashMap<(u8, u8), u8>> = JsonCodec::new();
        let result = codec.encode(&std::collections::HashMap::from([((1, 2), 3)]));
        assert!(matches!(result.unwrap_err(), EncodeError::Json(_)));
    }

    #[cfg(feature = "msgpack")]
    #[test]
    fn msgpack_codec_encodes_to_binary() {
        let codec: MsgPackCodec<TestMsg, TestMsg> = MsgPackCodec::new();
        let frame = codec.encode(&sample()).unwrap();
        assert!(matches!(frame, Message::Binary(_)));
    }

    #[cfg(feature = "msgpack")]
    #[test]
    fn msgpack_codec_round_trips_binary() {
        let codec: MsgPackCodec<TestMsg, TestMsg> = MsgPackCodec::new();
        let frame = codec.encode(&sample()).unwrap();
        assert_eq!(codec.decode(data(frame)).unwrap(), sample());
    }

    #[cfg(feature = "msgpack")]
    #[test]
    fn msgpack_codec_rejects_text_message() {
        let codec: MsgPackCodec<TestMsg, TestMsg> = MsgPackCodec::new();
        let result = codec.decode(DataMessage::Text("not msgpack".into()));
        assert!(
            matches!(
                &result,
                Err(DecodeError::UnexpectedMessage(DataMessage::Text(t))) if t.as_str() == "not msgpack"
            ),
            "got {result:?}"
        );
    }

    #[cfg(feature = "msgpack")]
    #[test]
    fn msgpack_codec_surfaces_decode_failure_as_msgpack() {
        let codec: MsgPackCodec<TestMsg, TestMsg> = MsgPackCodec::new();
        let result = codec.decode(DataMessage::Binary(Bytes::from_static(b"not msgpack")));
        assert!(matches!(result.unwrap_err(), DecodeError::MsgPack(_)));
    }

    #[test]
    fn raw_codec_round_trips_text() {
        let codec = RawCodec::new();
        let frame = Message::Text("raw text".into());
        assert_eq!(codec.encode(&frame).unwrap(), frame);
    }

    #[test]
    fn raw_codec_round_trips_binary() {
        let codec = RawCodec::new();
        let frame = Message::Binary(Bytes::from_static(b"raw bytes"));
        assert_eq!(codec.encode(&frame).unwrap(), frame);
    }

    #[test]
    fn raw_codec_passes_protocol_frames_through() {
        // RawCodec's encode doesn't filter: a Ping goes out unchanged.
        let codec = RawCodec::new();
        let frame = Message::Ping(Bytes::from_static(b"ping"));
        assert_eq!(codec.encode(&frame).unwrap(), frame);
    }

    #[test]
    fn raw_codec_decodes_to_the_same_data_message() {
        let message = DataMessage::Binary(Bytes::from_static(b"raw"));
        assert_eq!(RawCodec::new().decode(message.clone()).unwrap(), message);
    }

    #[test]
    fn data_message_converts_back_to_the_same_message() {
        assert_eq!(
            Message::from(DataMessage::Text("hi".into())),
            Message::Text("hi".into())
        );
        assert_eq!(
            Message::from(DataMessage::Binary(Bytes::from_static(b"\x01"))),
            Message::Binary(Bytes::from_static(b"\x01")),
        );
    }

    #[test]
    fn a_data_frame_converts_to_the_same_data_message() {
        assert_eq!(
            DataMessage::try_from(Message::Text("hi".into())),
            Ok(DataMessage::Text("hi".into()))
        );
        assert_eq!(
            DataMessage::try_from(Message::Binary(Bytes::from_static(b"\x01"))),
            Ok(DataMessage::Binary(Bytes::from_static(b"\x01")))
        );
    }

    #[test]
    fn a_data_message_reads_as_its_payload_bytes_whatever_its_kind() {
        let text = DataMessage::Text("hé".into());
        assert_eq!(text.len(), 3);
        assert!(!text.is_empty());
        assert_eq!(text.into_bytes(), Bytes::from_static("hé".as_bytes()));
        let binary = DataMessage::Binary(Bytes::new());
        assert_eq!(binary.len(), 0);
        assert!(binary.is_empty());
        assert_eq!(binary.into_bytes(), Bytes::new());
    }

    #[test]
    fn a_control_frame_is_handed_back() {
        let ping = Message::Ping(Bytes::from_static(b"ping"));
        assert_eq!(DataMessage::try_from(ping.clone()), Err(ping));
        let close = Message::Close(None);
        assert_eq!(DataMessage::try_from(close.clone()), Err(close));
    }

    /// The data message an encoded frame carries.
    fn data(frame: Message) -> DataMessage {
        DataMessage::try_from(frame).expect("a data frame")
    }

    // The codecs are `Copy`, so `let _ = c.clone();` would normally be
    // `clippy::clone_on_copy`. We explicitly want to exercise the manual Clone
    // impls so the codec module reaches full coverage.
    #[allow(clippy::clone_on_copy)]
    #[test]
    fn json_codec_debug_default_clone() {
        let codec: JsonCodec<TestMsg, TestMsg> = JsonCodec::default();
        let _cloned = codec.clone();
        assert_eq!(format!("{codec:?}"), "JsonCodec");
    }

    #[cfg(feature = "msgpack")]
    #[allow(clippy::clone_on_copy)]
    #[test]
    fn msgpack_codec_debug_default_clone() {
        let codec: MsgPackCodec<TestMsg, TestMsg> = MsgPackCodec::default();
        let _cloned = codec.clone();
        assert_eq!(format!("{codec:?}"), "MsgPackCodec");
    }

    #[allow(clippy::clone_on_copy)]
    #[test]
    fn raw_codec_debug_clone() {
        let codec = RawCodec::new();
        let _cloned = codec.clone();
        assert_eq!(format!("{codec:?}"), "RawCodec");
    }
}
