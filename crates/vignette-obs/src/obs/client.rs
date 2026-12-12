//! An obs-websocket v5 client over JSON: Hello and Identify (with password authentication),
//! requests, request batches, events and close codes. Typed requests come from `protocol`; plugins
//! and one-shot commands use [`ObsClient::call_raw`].

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

use crate::json::JsonObject;

/// A typed obs-websocket request: its data, request type and response.
pub trait Request: Serialize {
    /// The `requestType`.
    const TYPE: &'static str;
    /// The `responseData`.
    type Response: DeserializeOwned;
}

/// What can go wrong talking to OBS.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum ObsError {
    /// OBS answered a request with an unsuccessful status.
    #[error("OBS request '{request_type}' failed with code {code}{}", comment.as_deref().map(|comment| format!(": {comment}")).unwrap_or_else(|| ".".into()))]
    Request {
        /// The request.
        request_type: String,
        /// obs-websocket's `RequestStatus` code.
        code: u16,
        /// OBS's explanation, if any.
        comment: Option<String>,
    },
    /// The connection could not be made or was lost.
    #[error("{message}")]
    Connection {
        /// What happened.
        message: String,
        /// The WebSocket close code, when OBS closed the connection.
        code: Option<u16>,
    },
    /// OBS sent something that is not what the request promises.
    #[error("OBS returned a malformed '{request_type}' response: {message}")]
    Malformed {
        /// The request.
        request_type: String,
        /// Why it did not decode.
        message: String,
    },
}

impl ObsError {
    /// The obs-websocket status or close code this error carries.
    pub fn code(&self) -> Option<u16> {
        match self {
            Self::Request { code, .. } => Some(*code),
            Self::Connection { code, .. } => *code,
            Self::Malformed { .. } => None,
        }
    }

    fn connection(message: impl Into<String>) -> Self {
        Self::Connection { message: message.into(), code: None }
    }
}

/// One request in a batch.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchRequest {
    /// The `requestType`.
    pub request_type: String,
    /// The `requestData`.
    pub request_data: JsonObject,
}

impl BatchRequest {
    /// A batch entry for a typed request.
    pub fn of<R: Request>(request: &R) -> Self {
        let data = match serde_json::to_value(request) {
            Ok(Value::Object(data)) => data,
            _ => JsonObject::new(),
        };
        Self { request_type: R::TYPE.to_owned(), request_data: data }
    }
}

/// One response of a batch, in request order.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchResponse {
    /// The `requestType`.
    pub request_type: String,
    /// Whether it succeeded.
    pub ok: bool,
    /// obs-websocket's status code.
    pub code: u16,
    /// OBS's explanation of a failure.
    pub comment: Option<String>,
    /// The `responseData`.
    pub response_data: JsonObject,
}

/// Something OBS sent besides responses.
#[derive(Debug, Clone)]
pub enum ObsEvent {
    /// An obs-websocket event, e.g. `SceneItemCreated`.
    Event {
        /// The `eventType`.
        event_type: String,
        /// The `eventData`.
        data: JsonObject,
    },
    /// The connection closed; `code` is the WebSocket close code, if OBS sent one.
    Closed {
        /// The close code; 1006 when the connection dropped without one.
        code: Option<u16>,
        /// Why, if OBS said.
        reason: String,
    },
}

/// Versions negotiated on connect.
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    /// What OBS's Hello reported.
    pub obs_websocket_version: String,
    /// The RPC version both agreed on.
    pub negotiated_rpc_version: u32,
}

type Pending = HashMap<String, oneshot::Sender<Result<Value, ObsError>>>;

struct Shared {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Mutex<Pending>,
    events: broadcast::Sender<ObsEvent>,
    next_id: AtomicU64,
}

/// A connected obs-websocket session. Cloning shares the connection.
#[derive(Clone)]
pub struct ObsClient {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ObsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObsClient").finish_non_exhaustive()
    }
}

impl ObsClient {
    /// Connects, authenticates with `password` if OBS asks for one, and identifies with RPC
    /// version 1 and every non-high-volume event.
    pub async fn connect(url: &str, password: Option<&str>) -> Result<(Self, ConnectionInfo), ObsError> {
        let mut request = url
            .into_client_request()
            .map_err(|error| ObsError::connection(format!("Invalid OBS URL '{url}': {error}")))?;
        request.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("obswebsocket.json"));
        vignette_target::tls::install_default_provider();
        let (socket, _) =
            tokio_tungstenite::connect_async(request).await.map_err(|error| ObsError::connection(error.to_string()))?;
        let (mut sink, mut source) = socket.split();

        // Hello, then Identify, then Identified.
        let hello = next_json(&mut source).await?;
        if hello["op"] != 0 {
            return Err(ObsError::connection("OBS did not say Hello."));
        }
        let version = hello["d"]["obsWebSocketVersion"].as_str().unwrap_or_default().to_owned();
        let mut identify = json!({ "rpcVersion": 1 });
        if let Some(challenge) = hello["d"].get("authentication") {
            let Some(password) = password else {
                return Err(ObsError::Connection {
                    message: "OBS asks for a password, and none was given.".into(),
                    code: Some(4009),
                });
            };
            let salt = challenge["salt"].as_str().unwrap_or_default();
            let challenge = challenge["challenge"].as_str().unwrap_or_default();
            identify["authentication"] = authentication(password, salt, challenge).into();
        }
        sink.send(Message::text(json!({ "op": 1, "d": identify }).to_string()))
            .await
            .map_err(|error| ObsError::connection(error.to_string()))?;
        let identified = next_json(&mut source).await?;
        if identified["op"] != 2 {
            return Err(ObsError::connection("OBS did not identify the session."));
        }
        let rpc = identified["d"]["negotiatedRpcVersion"].as_u64().unwrap_or(1) as u32;

        let (outgoing, mut queue) = mpsc::unbounded_channel::<Message>();
        let (events, _) = broadcast::channel(1024);
        let shared =
            Arc::new(Shared { outgoing, pending: Mutex::new(HashMap::new()), events, next_id: AtomicU64::new(1) });

        tokio::spawn(async move {
            while let Some(message) = queue.recv().await {
                let closing = matches!(message, Message::Close(_));
                if sink.send(message).await.is_err() || closing {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let reader = Arc::clone(&shared);
        tokio::spawn(async move {
            let (code, reason) = read_loop(&reader, &mut source).await;
            let error = ObsError::Connection {
                message: if reason.is_empty() {
                    format!("The OBS connection closed (code {}).", code.unwrap_or(1006))
                } else {
                    reason.clone()
                },
                code,
            };
            for (_, waiter) in reader.pending.lock().await.drain() {
                let _ = waiter.send(Err(error.clone()));
            }
            let _ = reader.events.send(ObsEvent::Closed { code, reason });
        });

        Ok((Self { shared }, ConnectionInfo { obs_websocket_version: version, negotiated_rpc_version: rpc }))
    }

    /// Events and the close, from now on.
    pub fn events(&self) -> broadcast::Receiver<ObsEvent> {
        self.shared.events.subscribe()
    }

    /// Sends a typed request.
    pub async fn call<R: Request>(&self, request: &R) -> Result<R::Response, ObsError> {
        let data = match serde_json::to_value(request) {
            Ok(Value::Object(data)) => data,
            _ => JsonObject::new(),
        };
        let response = self.call_raw(R::TYPE, data).await?;
        serde_json::from_value(Value::Object(response))
            .map_err(|error| ObsError::Malformed { request_type: R::TYPE.to_owned(), message: error.to_string() })
    }

    /// Sends any request and returns its `responseData` (empty when OBS sends none).
    pub async fn call_raw(&self, request_type: &str, request_data: JsonObject) -> Result<JsonObject, ObsError> {
        let id = self.request_id();
        let message = json!({
            "op": 6,
            "d": { "requestType": request_type, "requestId": id, "requestData": request_data },
        });
        let response = self.exchange(id, message).await?;
        response_of(request_type, &response)
    }

    /// Sends a batch, run in order; with `halt_on_failure`, OBS stops at the first failure and
    /// returns fewer responses.
    pub async fn call_batch(
        &self,
        requests: &[BatchRequest],
        halt_on_failure: bool,
    ) -> Result<Vec<BatchResponse>, ObsError> {
        let id = self.request_id();
        let entries: Vec<Value> = requests
            .iter()
            .map(|request| json!({ "requestType": request.request_type, "requestData": request.request_data }))
            .collect();
        let message = json!({
            "op": 8,
            "d": { "requestId": id, "haltOnFailure": halt_on_failure, "requests": entries },
        });
        let response = self.exchange(id, message).await?;
        let results = response["results"].as_array().cloned().unwrap_or_default();
        Ok(results
            .iter()
            .map(|result| {
                let status = &result["requestStatus"];
                BatchResponse {
                    request_type: result["requestType"].as_str().unwrap_or_default().to_owned(),
                    ok: status["result"].as_bool().unwrap_or(false),
                    code: status["code"].as_u64().unwrap_or(0) as u16,
                    comment: status["comment"].as_str().map(str::to_owned),
                    response_data: result["responseData"].as_object().cloned().unwrap_or_default(),
                }
            })
            .collect())
    }

    /// Closes the connection.
    pub fn disconnect(&self) {
        let _ = self.shared.outgoing.send(Message::Close(Some(CloseFrame { code: 1000u16.into(), reason: "".into() })));
    }

    fn request_id(&self) -> String {
        self.shared.next_id.fetch_add(1, Ordering::Relaxed).to_string()
    }

    async fn exchange(&self, id: String, message: Value) -> Result<Value, ObsError> {
        let (sender, receiver) = oneshot::channel();
        self.shared.pending.lock().await.insert(id.clone(), sender);
        if self.shared.outgoing.send(Message::text(message.to_string())).is_err() {
            self.shared.pending.lock().await.remove(&id);
            return Err(ObsError::connection("The OBS connection is closed."));
        }
        receiver.await.unwrap_or_else(|_| Err(ObsError::connection("The OBS connection is closed.")))
    }
}

/// obs-websocket's authentication string: base64(sha256(base64(sha256(password + salt)) + challenge)).
fn authentication(password: &str, salt: &str, challenge: &str) -> String {
    let engine = base64::engine::general_purpose::STANDARD;
    let secret = engine.encode(Sha256::digest(format!("{password}{salt}")));
    engine.encode(Sha256::digest(format!("{secret}{challenge}")))
}

fn response_of(request_type: &str, response: &Value) -> Result<JsonObject, ObsError> {
    let status = &response["requestStatus"];
    if status["result"].as_bool() != Some(true) {
        return Err(ObsError::Request {
            request_type: request_type.to_owned(),
            code: status["code"].as_u64().unwrap_or(0) as u16,
            comment: status["comment"].as_str().map(str::to_owned),
        });
    }
    Ok(response["responseData"].as_object().cloned().unwrap_or_default())
}

type Source = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

async fn next_json(source: &mut Source) -> Result<Value, ObsError> {
    loop {
        match source.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text).map_err(|error| ObsError::connection(error.to_string()));
            }
            Some(Ok(Message::Close(frame))) => {
                return Err(ObsError::Connection {
                    message: frame
                        .as_ref()
                        .map(|frame| frame.reason.to_string())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "OBS closed the connection.".into()),
                    code: frame.map(|frame| u16::from(frame.code)),
                });
            }
            Some(Ok(_)) => continue,
            Some(Err(error)) => return Err(ObsError::connection(error.to_string())),
            None => return Err(ObsError::connection("OBS closed the connection.")),
        }
    }
}

/// Dispatches responses and events until the connection ends; returns its close code and reason.
async fn read_loop(shared: &Shared, source: &mut Source) -> (Option<u16>, String) {
    while let Some(frame) = source.next().await {
        let text = match frame {
            Ok(Message::Text(text)) => text.to_string(),
            Ok(Message::Close(frame)) => {
                return match frame {
                    Some(frame) => (Some(u16::from(frame.code)), frame.reason.to_string()),
                    None => (Some(1005), String::new()),
                };
            }
            Ok(_) => continue,
            Err(_) => return (Some(1006), String::new()),
        };
        let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
        match message["op"].as_u64() {
            Some(5) => {
                let event_type = message["d"]["eventType"].as_str().unwrap_or_default().to_owned();
                let data = message["d"]["eventData"].as_object().cloned().unwrap_or_default();
                let _ = shared.events.send(ObsEvent::Event { event_type, data });
            }
            Some(7 | 9) => {
                let id = message["d"]["requestId"].as_str().unwrap_or_default().to_owned();
                if let Some(waiter) = shared.pending.lock().await.remove(&id) {
                    let _ = waiter.send(Ok(message["d"].clone()));
                }
            }
            _ => {}
        }
    }
    (Some(1006), String::new())
}
