//! Stdio compatibility layer for MCP clients that speak a newer handshake than rmcp 0.3.2.
//!
//! MCP 2026-07-28 (SEP-2575) clients send `server/discover` before `initialize` and
//! expect a legacy server to answer with JSON-RPC `-32601`. rmcp 0.3.2 decodes each
//! stdio line straight into `ClientJsonRpcMessage`. An unknown method fails that
//! decode, the async-rw transport treats the failure as EOF, and `serve` exits with
//! `ConnectionClosed("initialized request")`. The same state machine then accepts
//! only `initialize`, followed only by `notifications/initialized`.
//!
//! This is the approach from
//! <https://github.com/Adancurusul/embedded-debugger-mcp/pull/9> by Alka-q, moved out
//! of `main` and tightened so those frames never reach rmcp:
//!
//! - unknown methods, including `server/discover`, get `-32601` and the stream stays up
//! - JSON that does not parse gets `-32700`; a malformed `initialize` gets `-32602`
//! - JSON-RPC batches are rejected and do not change the handshake
//! - before `initialize` is forwarded, other requests are rejected (`ping` is answered here)
//! - `notifications/initialized` is dropped if it arrives before `initialize`; other
//!   pre-handshake notifications are dropped too
//! - requests that arrive after `initialize` but before `notifications/initialized`
//!   are held and forwarded, in order, once that notification is forwarded

use rmcp::model::{ClientJsonRpcMessage, InitializeRequestParam};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;
use tracing::debug;

const DUPLEX_CAPACITY: usize = 1024 * 1024;
/// Requests held between `initialize` and `notifications/initialized`.
const MAX_DEFERRED_REQUESTS: usize = 64;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// `ClientRequest` methods rmcp 0.3.2 can decode. Anything else with an id is
/// "method not found" rather than a frame we can safely hand to the codec.
fn is_known_client_request(method: &str) -> bool {
    matches!(
        method,
        "ping"
            | "initialize"
            | "completion/complete"
            | "logging/setLevel"
            | "prompts/get"
            | "prompts/list"
            | "resources/list"
            | "resources/templates/list"
            | "resources/read"
            | "resources/subscribe"
            | "resources/unsubscribe"
            | "tools/call"
            | "tools/list"
    )
}

fn is_notification_method(method: &str) -> bool {
    method.starts_with("notifications/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    PreInitialize,
    AwaitingInitialized,
    Ready,
}

#[derive(Debug, Default)]
struct CompatState {
    phase: Phase,
    deferred: VecDeque<String>,
}

#[derive(Debug, PartialEq)]
enum Outbound {
    /// One JSON-RPC object rmcp 0.3.2 accepts as `ClientJsonRpcMessage`.
    Forward(String),
    /// One JSON value written to the client. Batches are a JSON array.
    Respond(Value),
}

/// Wrap process stdin/stdout for `ServiceExt::serve`.
pub fn compat_stdio() -> (DuplexStream, DuplexStream) {
    compat_transport(tokio::io::stdin(), tokio::io::stdout())
}

/// Wrap an MCP stdio byte stream.
///
/// The returned `(read, write)` pair is the end passed to `ServiceExt::serve`.
/// `stdin` is the client-to-server direction and `stdout` is server-to-client.
pub fn compat_transport<R, W>(stdin: R, stdout: W) -> (DuplexStream, DuplexStream)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (rmcp_read, mut rmcp_read_tx) = tokio::io::duplex(DUPLEX_CAPACITY);
    let (mut rmcp_write_rx, rmcp_write) = tokio::io::duplex(DUPLEX_CAPACITY);
    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let stdout_from_rmcp = stdout_tx.clone();

    tokio::spawn(async move {
        let mut reader = BufReader::new(&mut rmcp_write_rx);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    if stdout_from_rmcp.send(line.as_bytes().to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    debug!(%err, "stdio compat stopped reading server output");
                    break;
                }
            }
        }
    });

    tokio::spawn(async move {
        let mut stdout = stdout;
        while let Some(bytes) = stdout_rx.recv().await {
            if stdout.write_all(&bytes).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(stdin);
        let mut line = String::new();
        let mut state = CompatState::default();
        loop {
            line.clear();
            let n = match reader.read_line(&mut line).await {
                Ok(n) => n,
                Err(err) => {
                    debug!(%err, "stdio compat stopped reading client input");
                    break;
                }
            };
            if n == 0 {
                break;
            }
            for effect in dispatch_line(&mut state, &line) {
                match effect {
                    Outbound::Forward(payload) => {
                        if write_frame(&mut rmcp_read_tx, &payload).await.is_err() {
                            return;
                        }
                    }
                    Outbound::Respond(value) => {
                        debug!(%value, "stdio compat response");
                        let Some(frame) = frame_value(&value) else {
                            continue;
                        };
                        if stdout_tx.send(frame).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    (rmcp_read, rmcp_write)
}

async fn write_frame<W>(writer: &mut W, payload: &str) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(payload.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

fn frame_value(value: &Value) -> Option<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

fn dispatch_line(state: &mut CompatState, line: &str) -> Vec<Outbound> {
    let trimmed = line.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Vec::new();
    }

    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
            return vec![respond(Value::Null, PARSE_ERROR, "Parse error")];
        }
    };

    match value {
        Value::Array(items) => dispatch_batch(&items),
        Value::Object(_) => dispatch_object(state, value),
        _ => vec![respond(Value::Null, INVALID_REQUEST, "Invalid Request")],
    }
}

fn dispatch_batch(items: &[Value]) -> Vec<Outbound> {
    if items.is_empty() {
        return vec![respond(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: empty batch",
        )];
    }

    // MCP does not use JSON-RPC batches. Answer each call that carries an id so
    // the client is not left waiting, and do not let the batch touch handshake state.
    let mut responses = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            responses.push(error_object(
                Value::Null,
                INVALID_REQUEST,
                "JSON-RPC batches are not supported",
            ));
            continue;
        };
        let method = object.get("method").and_then(Value::as_str);
        let id_present = matches!(object.get("id"), Some(Value::String(_) | Value::Number(_)));
        // A member without an id is a notification. JSON-RPC forbids a response.
        if method.is_some() && !id_present {
            continue;
        }
        let id = if id_present {
            correlation_id_in_map(object)
        } else {
            Value::Null
        };
        responses.push(error_object(
            id,
            INVALID_REQUEST,
            "JSON-RPC batches are not supported",
        ));
    }

    if responses.is_empty() {
        Vec::new()
    } else {
        vec![Outbound::Respond(Value::Array(responses))]
    }
}

fn dispatch_object(state: &mut CompatState, mut value: Value) -> Vec<Outbound> {
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let notification = method.as_deref().is_some_and(is_notification_method);

    {
        let Some(object) = value.as_object_mut() else {
            return vec![respond(Value::Null, INVALID_REQUEST, "Invalid Request")];
        };
        if let Err(error) = ensure_jsonrpc(object) {
            if notification {
                return Vec::new();
            }
            return vec![Outbound::Respond(error)];
        }
        normalize_initialize_params(object);
    }

    let Some(payload) = serde_json::to_string(&value).ok() else {
        return vec![respond(
            correlation_id(&value),
            INVALID_REQUEST,
            "Invalid Request",
        )];
    };
    let decoded = serde_json::from_str::<ClientJsonRpcMessage>(&payload).is_ok();

    match method.as_deref() {
        Some(method) if is_notification_method(method) => {
            dispatch_notification(state, method, decoded, payload)
        }
        Some(method) => dispatch_request(state, method, &value, decoded, payload),
        None => dispatch_without_method(state, &value, decoded, payload),
    }
}

fn ensure_jsonrpc(object: &mut Map<String, Value>) -> Result<(), Value> {
    let invalid_version = match object.get("jsonrpc") {
        None => false,
        Some(Value::String(version)) if version == "2.0" => return Ok(()),
        Some(_) => true,
    };
    if invalid_version {
        return Err(error_object(
            correlation_id_in_map(object),
            INVALID_REQUEST,
            "Invalid Request: jsonrpc version must be \"2.0\"",
        ));
    }
    object.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    Ok(())
}

/// Fill the optional `initialize` fields rmcp requires when a client omits them.
fn normalize_initialize_params(object: &mut Map<String, Value>) {
    if object.get("method").and_then(Value::as_str) != Some("initialize") {
        return;
    }
    let Some(params) = object.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    if params.get("capabilities").is_none_or(Value::is_null) {
        params.insert("capabilities".to_owned(), serde_json::json!({}));
    }
    if params.get("clientInfo").is_none_or(Value::is_null) {
        params.insert(
            "clientInfo".to_owned(),
            serde_json::json!({"name": "mcp-client", "version": "1.0.0"}),
        );
    }
}

fn dispatch_without_method(
    state: &CompatState,
    value: &Value,
    decoded: bool,
    payload: String,
) -> Vec<Outbound> {
    let is_response = value.get("result").is_some() || value.get("error").is_some();
    if is_response {
        // A client response (sampling, roots/list) is only safe once the
        // service loop is running. Before that, rmcp is blocked in `serve`
        // waiting for initialize / notifications/initialized.
        if decoded && state.phase == Phase::Ready {
            return vec![Outbound::Forward(payload)];
        }
        return Vec::new();
    }
    vec![respond(
        correlation_id(value),
        INVALID_REQUEST,
        "Invalid Request",
    )]
}

fn dispatch_notification(
    state: &mut CompatState,
    method: &str,
    decoded: bool,
    payload: String,
) -> Vec<Outbound> {
    if !decoded {
        debug!(method, "dropping notification rmcp cannot decode");
        return Vec::new();
    }
    match state.phase {
        Phase::PreInitialize => {
            debug!(method, "dropping notification before initialize");
            Vec::new()
        }
        Phase::AwaitingInitialized if method == "notifications/initialized" => {
            accept_initialized(state, payload)
        }
        Phase::AwaitingInitialized => {
            debug!(
                method,
                "dropping notification before notifications/initialized"
            );
            Vec::new()
        }
        Phase::Ready => vec![Outbound::Forward(payload)],
    }
}

fn accept_initialized(state: &mut CompatState, payload: String) -> Vec<Outbound> {
    state.phase = Phase::Ready;
    let mut outbound = Vec::with_capacity(state.deferred.len() + 1);
    outbound.push(Outbound::Forward(payload));
    outbound.extend(state.deferred.drain(..).map(Outbound::Forward));
    outbound
}

fn dispatch_request(
    state: &mut CompatState,
    method: &str,
    value: &Value,
    decoded: bool,
    payload: String,
) -> Vec<Outbound> {
    if !request_id_is_usable(value) {
        return vec![respond(
            correlation_id(value),
            INVALID_REQUEST,
            "Invalid Request: id must be a string or number",
        )];
    }

    if !decoded {
        return vec![undecodable_request(method, value)];
    }

    match state.phase {
        Phase::PreInitialize if method == "initialize" => {
            state.phase = Phase::AwaitingInitialized;
            vec![Outbound::Forward(payload)]
        }
        Phase::PreInitialize if method == "ping" => vec![respond_result(correlation_id(value))],
        Phase::PreInitialize => vec![respond(
            correlation_id(value),
            INVALID_REQUEST,
            "Invalid Request: server has not received initialize",
        )],
        Phase::AwaitingInitialized if method == "initialize" => vec![respond(
            correlation_id(value),
            INVALID_REQUEST,
            "Invalid Request: initialize already received",
        )],
        Phase::AwaitingInitialized if method == "ping" => {
            vec![respond_result(correlation_id(value))]
        }
        Phase::AwaitingInitialized => defer_request(state, value, payload),
        Phase::Ready if method == "initialize" => vec![respond(
            correlation_id(value),
            INVALID_REQUEST,
            "Invalid Request: server is already initialized",
        )],
        Phase::Ready => vec![Outbound::Forward(payload)],
    }
}

fn undecodable_request(method: &str, value: &Value) -> Outbound {
    let id = correlation_id(value);
    if is_known_client_request(method) && request_id_is_forwardable(value) {
        respond(id, INVALID_PARAMS, &invalid_params_message(method, value))
    } else if is_known_client_request(method) {
        // The id is a number rmcp's `RequestId` (u32 or string) will not decode.
        // Forwarding it would fail the codec and close the stream.
        respond(
            id,
            INVALID_REQUEST,
            "Invalid Request: id must be a string or u32",
        )
    } else {
        respond(id, METHOD_NOT_FOUND, &format!("Method not found: {method}"))
    }
}

fn invalid_params_message(method: &str, value: &Value) -> String {
    if method == "initialize" {
        let detail = match value.get("params") {
            None => "missing params".to_owned(),
            Some(params) => {
                match serde_json::from_value::<InitializeRequestParam>(params.clone()) {
                    Ok(_) => "parameters were rejected by the MCP schema".to_owned(),
                    Err(err) => err.to_string(),
                }
            }
        };
        return format!("Invalid params: {detail}");
    }
    format!("Invalid params for {method}")
}

fn defer_request(state: &mut CompatState, value: &Value, payload: String) -> Vec<Outbound> {
    if state.deferred.len() >= MAX_DEFERRED_REQUESTS {
        return vec![respond(
            correlation_id(value),
            INVALID_REQUEST,
            "Invalid Request: too many requests before notifications/initialized",
        )];
    }
    state.deferred.push_back(payload);
    Vec::new()
}

fn request_id_is_usable(value: &Value) -> bool {
    matches!(value.get("id"), Some(Value::String(_) | Value::Number(_)))
}

fn request_id_is_forwardable(value: &Value) -> bool {
    match value.get("id") {
        Some(Value::String(_)) => true,
        Some(Value::Number(number)) => number.as_u64().is_some_and(|id| id <= u64::from(u32::MAX)),
        _ => false,
    }
}

fn correlation_id(value: &Value) -> Value {
    match value.get("id") {
        Some(id @ (Value::String(_) | Value::Number(_))) => id.clone(),
        _ => Value::Null,
    }
}

fn correlation_id_in_map(object: &Map<String, Value>) -> Value {
    match object.get("id") {
        Some(id @ (Value::String(_) | Value::Number(_))) => id.clone(),
        _ => Value::Null,
    }
}

fn error_object(id: Value, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn respond(id: Value, code: i64, message: &str) -> Outbound {
    Outbound::Respond(error_object(id, code, message))
}

fn respond_result(id: Value) -> Outbound {
    Outbound::Respond(serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {}
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn error_code(value: &Value) -> i64 {
        value["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("no error code in {value}"))
    }

    fn sole(outbound: Vec<Outbound>) -> Outbound {
        assert_eq!(outbound.len(), 1, "expected one effect, got {outbound:?}");
        outbound.into_iter().next().expect("length checked")
    }

    fn response_of(outbound: Vec<Outbound>) -> Value {
        match sole(outbound) {
            Outbound::Respond(value) => value,
            Outbound::Forward(payload) => panic!("forwarded {payload}"),
        }
    }

    fn assert_rmcp_accepts(payload: &str) {
        serde_json::from_str::<ClientJsonRpcMessage>(payload).unwrap_or_else(|err| {
            panic!("rmcp rejected forwarded frame {payload}: {err}");
        });
    }

    fn forward_of(outbound: Vec<Outbound>) -> Value {
        match sole(outbound) {
            Outbound::Forward(payload) => {
                assert_rmcp_accepts(&payload);
                serde_json::from_str(&payload).expect("json")
            }
            Outbound::Respond(value) => panic!("responded {value}"),
        }
    }

    fn forwards(outbound: Vec<Outbound>) -> Vec<Value> {
        outbound
            .into_iter()
            .map(|effect| match effect {
                Outbound::Forward(payload) => {
                    assert_rmcp_accepts(&payload);
                    serde_json::from_str(&payload).expect("json")
                }
                Outbound::Respond(value) => panic!("responded {value}"),
            })
            .collect()
    }

    fn drive_handshake(state: &mut CompatState) {
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#;
        let _ = forward_of(dispatch_line(state, init));
        let _ = forward_of(dispatch_line(
            state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ));
        assert_eq!(state.phase, Phase::Ready);
        assert!(state.deferred.is_empty());
    }

    #[test]
    fn discover_is_method_not_found_then_initialize_still_succeeds() {
        let mut state = CompatState::default();
        let response = response_of(dispatch_line(
            &mut state,
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\",\"params\":{\"protocolVersion\":\"2026-07-28\"}}\r\n",
        ));
        assert_eq!(error_code(&response), METHOD_NOT_FOUND);
        assert_eq!(response["id"], 1);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("server/discover"));
        assert_eq!(state.phase, Phase::PreInitialize);

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":"discover-1","method":"server/discover"}"#,
        ));
        assert_eq!(error_code(&response), METHOD_NOT_FOUND);
        assert_eq!(response["id"], "discover-1");

        // A non-u32 id must still be -32601 so SEP-2575 clients fall back.
        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":1.5,"method":"server/discover"}"#,
        ));
        assert_eq!(error_code(&response), METHOD_NOT_FOUND);
        assert_eq!(response["id"], json!(1.5));
        assert_eq!(state.phase, Phase::PreInitialize);

        // Pre-initialize discover must not consume the handshake. initialize
        // is still forwarded, and notifications/initialized reaches Ready.
        let forwarded = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        assert_eq!(forwarded["method"], "initialize");
        assert_eq!(forwarded["id"], 2);
        assert_eq!(state.phase, Phase::AwaitingInitialized);

        let forwarded = forwards(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ));
        assert_eq!(forwarded.len(), 1);
        assert_eq!(forwarded[0]["method"], "notifications/initialized");
        assert_eq!(state.phase, Phase::Ready);
        assert!(state.deferred.is_empty());

        let tools = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        ));
        assert_eq!(tools["method"], "tools/list");
        assert_eq!(tools["id"], 3);
    }

    #[test]
    fn parse_and_structural_errors_are_reported() {
        let mut state = CompatState::default();
        assert!(dispatch_line(&mut state, "\n").is_empty());
        assert!(dispatch_line(&mut state, "   ").is_empty());

        let response = response_of(dispatch_line(&mut state, "{"));
        assert_eq!(error_code(&response), PARSE_ERROR);
        assert!(response["id"].is_null());
        assert_eq!(response["error"]["message"], "Parse error");

        let response = response_of(dispatch_line(&mut state, "42"));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert!(response["id"].is_null());

        let response = response_of(dispatch_line(&mut state, "true"));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert_eq!(state.phase, Phase::PreInitialize);
    }

    #[test]
    fn pre_handshake_client_response_is_dropped() {
        let mut state = CompatState::default();
        let outbound = dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":4,"result":{"ignored":true}}"#,
        );
        assert!(outbound.is_empty());
        assert_eq!(state.phase, Phase::PreInitialize);
    }

    #[test]
    fn batches_are_rejected_without_changing_handshake() {
        let mut state = CompatState::default();
        let response = response_of(dispatch_line(&mut state, "[]"));
        assert!(response.is_object());
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert!(response["id"].is_null());
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("empty batch"));

        let response = response_of(dispatch_line(
            &mut state,
            r#"[{"jsonrpc":"2.0","id":1,"method":"server/discover"},{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}]"#,
        ));
        let items = response.as_array().expect("batch response is an array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], 1);
        assert_eq!(error_code(&items[0]), INVALID_REQUEST);
        assert_eq!(items[1]["id"], 2);
        assert_eq!(error_code(&items[1]), INVALID_REQUEST);
        assert!(items[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("batches"));
        assert_eq!(state.phase, Phase::PreInitialize);

        let outbound = dispatch_line(
            &mut state,
            r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        );
        assert!(outbound.is_empty());
        assert_eq!(state.phase, Phase::PreInitialize);

        let forwarded = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        ));
        assert_eq!(forwarded["method"], "initialize");
        assert_eq!(state.phase, Phase::AwaitingInitialized);
    }

    #[test]
    fn initialized_and_other_notifications_before_initialize_are_dropped() {
        let mut state = CompatState::default();
        assert!(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        )
        .is_empty());
        assert!(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#
        )
        .is_empty());
        assert!(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/not-a-real-one"}"#
        )
        .is_empty());
        assert_eq!(state.phase, Phase::PreInitialize);

        let forwarded = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        assert_eq!(forwarded["method"], "initialize");
    }

    #[test]
    fn requests_before_initialize_do_not_reach_rmcp() {
        let mut state = CompatState::default();
        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert_eq!(response["id"], 2);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("initialize"));
        assert_eq!(state.phase, Phase::PreInitialize);

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"tools/list"}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert!(response["id"].is_null());

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":null,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":"ping-1","method":"ping"}"#,
        ));
        assert!(response.get("error").is_none());
        assert_eq!(response["id"], "ping-1");
        assert_eq!(response["result"], json!({}));
        assert_eq!(state.phase, Phase::PreInitialize);
    }

    #[test]
    fn malformed_initialize_is_invalid_params_not_method_not_found() {
        let mut state = CompatState::default();
        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":"nope","clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        assert_eq!(error_code(&response), INVALID_PARAMS);
        assert_ne!(error_code(&response), METHOD_NOT_FOUND);
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("Invalid params"), "{message}");
        assert!(!message.to_ascii_lowercase().contains("method not found"));
        assert_eq!(state.phase, Phase::PreInitialize);

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{}}"#,
        ));
        assert_eq!(error_code(&response), INVALID_PARAMS);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("protocolVersion"));

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":5,"method":"initialize","params":[]}"#,
        ));
        assert_eq!(error_code(&response), INVALID_PARAMS);
        assert_eq!(state.phase, Phase::PreInitialize);

        // A corrected initialize is still accepted after the rejected ones.
        let forwarded = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":6,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        ));
        assert_eq!(forwarded["id"], 6);
        assert_eq!(state.phase, Phase::AwaitingInitialized);
    }

    #[test]
    fn initialize_fills_missing_capabilities_and_client_info() {
        let mut state = CompatState::default();
        let forwarded = forward_of(dispatch_line(
            &mut state,
            r#"{"id":4,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        ));
        assert_eq!(forwarded["jsonrpc"], "2.0");
        assert_eq!(forwarded["method"], "initialize");
        assert!(forwarded["params"]["capabilities"].is_object());
        assert_eq!(forwarded["params"]["clientInfo"]["name"], "mcp-client");
        assert_eq!(forwarded["params"]["clientInfo"]["version"], "1.0.0");
        assert_eq!(forwarded["params"]["protocolVersion"], "2025-06-18");

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"1.0","id":5,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert_eq!(state.phase, Phase::AwaitingInitialized);
    }

    #[test]
    fn requests_between_initialize_and_initialized_are_deferred() {
        let mut state = CompatState::default();
        let _ = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));

        assert!(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#
        )
        .is_empty());
        assert!(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .is_empty());
        assert!(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        )
        .is_empty());

        let discover = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":9,"method":"server/discover"}"#,
        ));
        assert_eq!(error_code(&discover), METHOD_NOT_FOUND);
        assert_eq!(state.deferred.len(), 2);

        let ping = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#,
        ));
        assert_eq!(ping["result"], json!({}));
        assert_eq!(state.deferred.len(), 2);

        let bad_call = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call"}"#,
        ));
        assert_eq!(error_code(&bad_call), INVALID_PARAMS);
        assert_eq!(state.deferred.len(), 2);

        let forwarded = forwards(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ));
        assert_eq!(forwarded.len(), 3);
        assert_eq!(forwarded[0]["method"], "notifications/initialized");
        assert_eq!(forwarded[1]["id"], 2);
        assert_eq!(forwarded[1]["method"], "tools/list");
        assert_eq!(forwarded[2]["id"], 3);
        assert_eq!(state.phase, Phase::Ready);
        assert!(state.deferred.is_empty());

        let roots = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#,
        ));
        assert_eq!(roots["method"], "notifications/roots/list_changed");
    }

    #[test]
    fn duplicate_initialize_is_rejected() {
        let mut state = CompatState::default();
        let _ = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert_eq!(state.phase, Phase::AwaitingInitialized);

        let _ = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ));
        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert_eq!(state.phase, Phase::Ready);
    }

    #[test]
    fn deferred_request_buffer_is_bounded() {
        let mut state = CompatState::default();
        let _ = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
        ));
        for id in 0..MAX_DEFERRED_REQUESTS {
            let line = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list"}}"#);
            assert!(
                dispatch_line(&mut state, &line).is_empty(),
                "request {id} should be deferred"
            );
        }
        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":1000,"method":"tools/list"}"#,
        ));
        assert_eq!(error_code(&response), INVALID_REQUEST);
        assert_eq!(response["id"], 1000);
        assert_eq!(state.deferred.len(), MAX_DEFERRED_REQUESTS);

        let forwarded = forwards(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ));
        assert_eq!(forwarded.len(), MAX_DEFERRED_REQUESTS + 1);
        assert_eq!(forwarded[0]["method"], "notifications/initialized");
        assert_eq!(forwarded[1]["id"], 0);
        assert_eq!(
            forwarded.last().expect("deferred")["id"],
            json!(MAX_DEFERRED_REQUESTS - 1)
        );
    }

    #[test]
    fn after_handshake_unknown_methods_and_bad_params_stay_on_the_stream() {
        let mut state = CompatState::default();
        drive_handshake(&mut state);

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":9,"method":"server/discover"}"#,
        ));
        assert_eq!(error_code(&response), METHOD_NOT_FOUND);

        let response = response_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call"}"#,
        ));
        assert_eq!(error_code(&response), INVALID_PARAMS);
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("tools/call"));

        let forwarded = forward_of(dispatch_line(
            &mut state,
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/list"}"#,
        ));
        assert_eq!(forwarded["method"], "tools/list");
        assert_eq!(forwarded["id"], 11);
    }

    async fn write_line(writer: &mut DuplexStream, line: &str) {
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn read_value(
        reader: &mut BufReader<DuplexStream>,
        serve_errors: &mut tokio::sync::mpsc::Receiver<String>,
        serve_task: &tokio::task::JoinHandle<()>,
    ) -> Value {
        if serve_task.is_finished() {
            let message = serve_errors.try_recv().unwrap_or_default();
            panic!("serve task exited early: {message}");
        }
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
        if let Ok(message) = serve_errors.try_recv() {
            panic!("serve failed: {message}");
        }
        let n = read
            .unwrap_or_else(|_| panic!("timed out waiting for a response; partial={line:?}"))
            .unwrap();
        assert!(n > 0, "eof waiting for a response");
        serde_json::from_str(line.trim()).unwrap_or_else(|err| {
            panic!("response was not json: {line:?}: {err}");
        })
    }

    #[tokio::test]
    async fn serve_path_survives_discover_noise_then_lists_tools() {
        use crate::tools::EmbeddedDebuggerToolHandler;
        use crate::Config;
        use rmcp::ServiceExt;

        let (mut client_in, server_in) = tokio::io::duplex(DUPLEX_CAPACITY);
        let (server_out, client_out) = tokio::io::duplex(DUPLEX_CAPACITY);
        let (rmcp_read, rmcp_write) = compat_transport(server_in, server_out);

        let (err_tx, mut err_rx) = tokio::sync::mpsc::channel::<String>(1);
        let serve_task = tokio::spawn(async move {
            let handler = EmbeddedDebuggerToolHandler::new(Config::default());
            let running = match handler.serve((rmcp_read, rmcp_write)).await {
                Ok(running) => running,
                Err(err) => {
                    let _ = err_tx.send(err.to_string()).await;
                    return;
                }
            };
            if let Err(err) = running.waiting().await {
                let _ = err_tx.send(err.to_string()).await;
            }
        });
        let mut client_out = BufReader::new(client_out);

        write_line(
            &mut client_in,
            r#"[{"jsonrpc":"2.0","id":90,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"batch","version":"0"}}}]"#,
        )
        .await;
        let batch = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert!(batch.is_array());
        assert_eq!(batch[0]["id"], 90);
        assert_eq!(error_code(&batch[0]), INVALID_REQUEST);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"protocolVersion":"2026-07-28"}}"#,
        )
        .await;
        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#,
        )
        .await;
        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        let discover = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(discover["id"], 1);
        assert_eq!(error_code(&discover), METHOD_NOT_FOUND);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .await;
        let early_tools = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(early_tools["id"], 2);
        assert_eq!(error_code(&early_tools), INVALID_REQUEST);

        write_line(&mut client_in, "{").await;
        let parsed = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert!(parsed["id"].is_null());
        assert_eq!(error_code(&parsed), PARSE_ERROR);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":"nope"}}"#,
        )
        .await;
        let bad_init = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(bad_init["id"], 3);
        assert_eq!(error_code(&bad_init), INVALID_PARAMS);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        )
        .await;
        let init = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(init["id"], 4);
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        let server_name = init["result"]["serverInfo"]["name"]
            .as_str()
            .expect("serverInfo.name");
        assert!(!server_name.is_empty(), "serverInfo.name was empty");
        assert!(init["result"]["capabilities"].is_object());

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#,
        )
        .await;
        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#,
        )
        .await;
        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        let deferred_tools = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(deferred_tools["id"], 5);
        assert_tool_names(&deferred_tools);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call"}"#,
        )
        .await;
        let bad_call = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(bad_call["id"], 6);
        assert_eq!(error_code(&bad_call), INVALID_PARAMS);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#,
        )
        .await;
        let tools = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(tools["id"], 7);
        assert_tool_names(&tools);

        write_line(
            &mut client_in,
            r#"[{"jsonrpc":"2.0","id":8,"method":"tools/list"},{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}]"#,
        )
        .await;
        let rejected_batch = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(rejected_batch.as_array().map(Vec::len), Some(1));
        assert_eq!(rejected_batch[0]["id"], 8);
        assert_eq!(error_code(&rejected_batch[0]), INVALID_REQUEST);

        write_line(
            &mut client_in,
            r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#,
        )
        .await;
        let ping = read_value(&mut client_out, &mut err_rx, &serve_task).await;
        assert_eq!(ping["id"], 9);
        assert!(ping["result"].is_object());
        assert!(
            !serve_task.is_finished(),
            "serve task exited after a full handshake"
        );

        drop(client_in);
        let joined = tokio::time::timeout(Duration::from_secs(2), serve_task)
            .await
            .expect("serve task did not stop after stdin closed");
        assert!(joined.is_ok(), "serve task panicked");
    }

    fn assert_tool_names(message: &Value) {
        let names: Vec<&str> = message["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list result missing tools: {message}"))
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(
            names.contains(&"list_probes"),
            "tools/list names: {names:?}"
        );
        assert!(names.contains(&"connect"), "tools/list names: {names:?}");
    }
}
