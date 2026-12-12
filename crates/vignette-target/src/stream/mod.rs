//! The stream a show's composer publishes: its message types, generated from the Zod schemas,
//! and readers that follow a stream URL over server-sent events or a WebSocket, reconnecting with
//! backoff as the TypeScript clients do.

// Without a transport, `connect` refuses every URL and the connection machinery goes unused.
#![cfg_attr(not(any(feature = "sse", feature = "websocket-stream")), allow(unused, unreachable_code))]

#[allow(missing_docs)]
#[rustfmt::skip]
mod generated;
mod sse;
mod validate;

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::Stream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub use generated::*;
pub use sse::{SseParser, SseRecord};
pub use validate::is_stable_id;

/// Why a stream could not be read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StreamError {
    /// A record or message is not a valid stream message; the stream ends.
    #[error("malformed stream message: {0}")]
    Malformed(String),
    /// The connection failed or ended; a reconnecting reader retries.
    #[error("stream connection failed: {0}")]
    Connection(String),
    /// No reader handles the URL's scheme.
    #[error("UNSUPPORTED_TRANSPORT: no stream transport handles \"{0}\"")]
    UnsupportedTransport(String),
}

/// Decodes one SSE record: `setup` carries the setup without its `kind`, `update` a snapshot,
/// `event` a show event. Other event names are not stream messages and yield `None`.
pub fn decode_sse_record(record: &SseRecord) -> Option<Result<StreamMessage, StreamError>> {
    let event = record.event.as_deref().unwrap_or("message");
    let data: serde_json::Value = match serde_json::from_str(&record.data) {
        Ok(data) => data,
        Err(error) => {
            return match event {
                "setup" | "update" | "event" => Some(Err(StreamError::Malformed(error.to_string()))),
                _ => None,
            };
        }
    };
    let message = match event {
        "setup" => {
            let mut setup = match data {
                serde_json::Value::Object(setup) => setup,
                _ => return Some(Err(StreamError::Malformed("setup is not an object".into()))),
            };
            setup.insert("kind".into(), "setup".into());
            serde_json::Value::Object(setup)
        }
        "update" => serde_json::json!({ "kind": "update", "snapshot": data }),
        "event" => serde_json::json!({ "kind": "event", "event": data }),
        _ => return None,
    };
    Some(decode_message_value(message))
}

/// Decodes one JSON stream message, as a WebSocket stream carries it.
pub fn decode_message(text: &str) -> Result<StreamMessage, StreamError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| StreamError::Malformed(error.to_string()))?;
    decode_message_value(value)
}

/// Decodes a message after checking it against the schema, and its IDs against the rules the
/// schema cannot express: a target may then rely on every range the schema states.
pub fn decode_message_value(value: serde_json::Value) -> Result<StreamMessage, StreamError> {
    validate::schema(&value).map_err(StreamError::Malformed)?;
    let message = serde_json::from_value(value).map_err(|error| StreamError::Malformed(error.to_string()))?;
    validate::rules(&message).map_err(StreamError::Malformed)?;
    Ok(message)
}

/// Reconnection delays: doubling from `initial` up to `maximum`.
#[derive(Debug, Clone, Copy)]
pub struct StreamRetry {
    /// The delay before the first reconnect. Default 500 ms.
    pub initial: Duration,
    /// The longest delay. Default 10 s.
    pub maximum: Duration,
}

impl Default for StreamRetry {
    fn default() -> Self {
        Self { initial: Duration::from_millis(500), maximum: Duration::from_secs(10) }
    }
}

impl StreamRetry {
    /// The delay before reconnect `attempt`, counting from 1.
    fn delay(&self, attempt: u32) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1));
        self.initial.saturating_mul(factor).min(self.maximum)
    }
}

/// A followed stream: messages in order, reconnecting until it is dropped or cancelled. A
/// malformed message ends it with [`StreamError::Malformed`].
pub struct MessageStream {
    receiver: mpsc::Receiver<Result<StreamMessage, StreamError>>,
    cancel: CancellationToken,
}

impl Stream for MessageStream {
    type Item = Result<StreamMessage, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for MessageStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl MessageStream {
    /// A stream fed by `messages`, for hosts that read the stream themselves.
    pub fn from_receiver(receiver: mpsc::Receiver<Result<StreamMessage, StreamError>>) -> Self {
        Self { receiver, cancel: CancellationToken::new() }
    }
}

/// Stream messages from stdin, one JSON message per line, and a receiver that fires when stdin
/// closes: how a JavaScript host feeds a runtime it runs as a child process. A malformed line ends the stream with its error, as a malformed SSE record does.
pub fn stdin() -> (MessageStream, tokio::sync::oneshot::Receiver<()>) {
    use tokio::io::AsyncBufReadExt;
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let message = decode_message(&line);
            let malformed = message.is_err();
            if sender.send(message).await.is_err() || malformed {
                break;
            }
        }
        // Keep reading after a malformed line ends the stream, so closing stdin still shuts down.
        while let Ok(Some(_)) = lines.next_line().await {}
        let _ = closed_tx.send(());
    });
    (MessageStream::from_receiver(receiver), closed_rx)
}

/// Follows the stream at `url`: server-sent events for `http:` and `https:`, a WebSocket for `ws:`
/// and `wss:`. Each new connection starts with the server's replay of setup and the latest update,
/// which converges a reconnected runtime.
pub fn connect(url: &str, retry: StreamRetry) -> Result<MessageStream, StreamError> {
    let parsed = url::Url::parse(url).map_err(|_| StreamError::UnsupportedTransport(url.into()))?;
    let transport = match parsed.scheme() {
        #[cfg(feature = "sse")]
        "http" | "https" => Transport::Sse,
        #[cfg(feature = "websocket-stream")]
        "ws" | "wss" => Transport::WebSocket,
        scheme => return Err(StreamError::UnsupportedTransport(format!("{scheme}:"))),
    };
    let (sender, receiver) = mpsc::channel(64);
    let cancel = CancellationToken::new();
    tokio::spawn(reconnect(url.to_owned(), transport, retry, sender, cancel.clone()));
    Ok(MessageStream { receiver, cancel })
}

#[derive(Clone, Copy)]
enum Transport {
    #[cfg(feature = "sse")]
    Sse,
    #[cfg(feature = "websocket-stream")]
    WebSocket,
}

/// What one connection ended with.
enum Ended {
    /// The connection failed or closed; reconnect.
    Retry(String),
    /// A malformed message, or the consumer went away; stop.
    Stop,
}

async fn reconnect(
    url: String,
    transport: Transport,
    retry: StreamRetry,
    sender: mpsc::Sender<Result<StreamMessage, StreamError>>,
    cancel: CancellationToken,
) {
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        tracing::debug!(%url, "stream connecting");
        let opened = Instant::now();
        let ended = tokio::select! {
            () = cancel.cancelled() => return,
            ended = connection(&url, transport, &sender) => ended,
        };
        match ended {
            Ended::Stop => return,
            Ended::Retry(reason) => tracing::debug!(%url, %reason, "stream connection ended"),
        }
        // A connection that lasted longer than its next backoff resets the count.
        if opened.elapsed() >= retry.delay(attempt + 1) {
            attempt = 0;
        }
        attempt += 1;
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(retry.delay(attempt)) => {}
        }
    }
}

async fn connection(
    url: &str,
    transport: Transport,
    sender: &mpsc::Sender<Result<StreamMessage, StreamError>>,
) -> Ended {
    match transport {
        #[cfg(feature = "sse")]
        Transport::Sse => sse::follow(url, sender).await,
        #[cfg(feature = "websocket-stream")]
        Transport::WebSocket => follow_websocket(url, sender).await,
    }
}

/// Sends a decoded message on; a malformed one is sent as its error and ends the stream.
async fn deliver(
    sender: &mpsc::Sender<Result<StreamMessage, StreamError>>,
    message: Result<StreamMessage, StreamError>,
) -> Option<Ended> {
    let malformed = message.is_err();
    if sender.send(message).await.is_err() || malformed {
        return Some(Ended::Stop);
    }
    None
}

#[cfg(feature = "websocket-stream")]
async fn follow_websocket(url: &str, sender: &mpsc::Sender<Result<StreamMessage, StreamError>>) -> Ended {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    crate::tls::install_default_provider();
    let (mut socket, _) = match tokio_tungstenite::connect_async(url).await {
        Ok(connected) => connected,
        Err(error) => return Ended::Retry(error.to_string()),
    };
    while let Some(frame) = socket.next().await {
        let text = match frame {
            Ok(Message::Text(text)) => text.to_string(),
            Ok(Message::Binary(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(Message::Close(_)) => return Ended::Retry("closed".into()),
            Ok(_) => continue,
            Err(error) => return Ended::Retry(error.to_string()),
        };
        if let Some(ended) = deliver(sender, decode_message(&text)).await {
            return ended;
        }
    }
    Ended::Retry("ended".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_doubles_up_to_the_maximum() {
        let retry = StreamRetry::default();
        assert_eq!(retry.delay(1), Duration::from_millis(500));
        assert_eq!(retry.delay(3), Duration::from_secs(2));
        assert_eq!(retry.delay(10), Duration::from_secs(10));
    }

    /// Numbers read as JavaScript wrote them: correctly rounded, so a value the composer wrote in
    /// its shortest form is the same `f64` here (the text page prints numbers as JavaScript does).
    /// Without serde_json's `float_roundtrip`, some came back one ulp off, even its own output.
    #[test]
    fn numbers_round_trip_exactly() {
        for value in [
            1.777_777_777_777_778_2e86_f64,
            0.300_000_000_000_000_04,
            1.920_333_323_333_333_7e102,
            5e-324,
            1.7976931348623157e308,
        ] {
            let text = serde_json::to_string(&value).expect("a number encodes");
            let parsed: f64 = serde_json::from_str(&text).expect("a number decodes");
            assert_eq!(parsed.to_bits(), value.to_bits(), "{text}");
        }
    }

    #[test]
    fn decodes_the_three_sse_events() {
        let setup = SseRecord {
            event: Some("setup".into()),
            data: r#"{"id":"show","canvas":{"width":1920,"height":1080},"assets":{"version":"v","entries":[]},"serve":{}}"#.into(),
        };
        assert!(matches!(decode_sse_record(&setup), Some(Ok(StreamMessage::SetupMessage(_)))));
        let event =
            SseRecord { event: Some("event".into()), data: r#"{"kind":"media:restart","sourceId":"a"}"#.into() };
        assert!(matches!(decode_sse_record(&event), Some(Ok(StreamMessage::EventMessage(_)))));
        let other = SseRecord { event: Some("ping".into()), data: "{}".into() };
        assert!(decode_sse_record(&other).is_none());
        let broken = SseRecord { event: Some("update".into()), data: "{".into() };
        assert!(matches!(decode_sse_record(&broken), Some(Err(StreamError::Malformed(_)))));
    }
}
