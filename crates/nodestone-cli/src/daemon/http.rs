// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! The daemon's loopback HTTP surface: `POST /api/rpc`, `GET /api/events`
//! (SSE), `GET /api/snapshot` and the embedded WebUI.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Value};

use super::Shared;
use crate::proto::{RpcRequest, RpcResponse};

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/rpc", post(rpc_endpoint))
        .route("/api/snapshot", get(snapshot_endpoint))
        .route("/api/events", get(events_endpoint))
        .route("/healthz", get(|| async { "ok" }))
        .fallback(not_found)
        .with_state(shared)
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// The WebUI is optional: it is compiled in only when its assets exist.
const WEBUI_HTML: &str = include_str!("webui.html");

async fn index(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    // The page reads the token from its own URL; still refuse to serve the
    // page to a wrong explicit token so a typo does not mask a broken link.
    let query = request.uri().query().unwrap_or("");
    if let Some(token) = query_param(query, "token") {
        if !token_ok(&shared, Some(&token)) {
            return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
        }
    } else if !token_ok(&shared, header_token(request.headers()).as_deref()) {
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    }
    let mut response = Html(WEBUI_HTML).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn header_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let value = value.strip_prefix("Bearer ")?;
    Some(value.trim().to_string())
}

fn token_ok(shared: &Shared, presented: Option<&str>) -> bool {
    let Some(presented) = presented else {
        return false;
    };
    // Constant-time comparison: the token is short, so a plain comparison is
    // fine, but keep the byte-wise shape to avoid short-circuiting on prefix.
    let expected = shared.token.as_bytes();
    let presented = presented.as_bytes();
    if expected.len() != presented.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(presented) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Parses one parameter from a raw query string (`%xx` and `+` decoded).
pub fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        if percent_decode(key) != name {
            continue;
        }
        return Some(percent_decode(value));
    }
    None
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    None => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn authorize(shared: &Shared, headers: &HeaderMap) -> Option<Response> {
    let presented = header_token(headers);
    if token_ok(shared, presented.as_deref()) {
        return None;
    }
    let body = Json(json!(RpcResponse {
        id: Value::Null,
        result: None,
        error: Some(crate::proto::RpcError::new(
            "unauthorized",
            "invalid or missing token"
        )),
    }));
    Some((StatusCode::UNAUTHORIZED, body).into_response())
}

fn client_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("X-NodeStone-Client")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

async fn rpc_endpoint(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Some(response) = authorize(&shared, &headers) {
        return response;
    }
    let request: RpcRequest = match serde_json::from_str(&body) {
        Ok(request) => request,
        Err(error) => {
            return Json(RpcResponse {
                id: Value::Null,
                result: None,
                error: Some(crate::proto::RpcError::invalid_argument(format!(
                    "invalid request body: {error}"
                ))),
            })
            .into_response();
        }
    };
    let client = client_id(&headers);
    let id = request.id.clone();
    let method = request.method.clone();
    let params = request.params.clone();
    let shared_for_call = Arc::clone(&shared);
    let outcome = tokio::task::spawn_blocking(move || {
        crate::daemon::rpc::call(&shared_for_call, client.as_deref(), &method, params)
    })
    .await;
    let response = match outcome {
        Ok(Ok(result)) => RpcResponse {
            id,
            result: Some(result),
            error: None,
        },
        Ok(Err(error)) => RpcResponse {
            id,
            result: None,
            error: Some(error),
        },
        Err(error) => RpcResponse {
            id,
            result: None,
            error: Some(crate::proto::RpcError::internal(format!(
                "daemon handler failed: {error}"
            ))),
        },
    };
    Json(response).into_response()
}

async fn snapshot_endpoint(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize(&shared, &headers) {
        return response;
    }
    let snapshot = shared.snapshot();
    Json(snapshot).into_response()
}

async fn events_endpoint(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let query = request.uri().query().unwrap_or("").to_string();
    let presented = query_param(&query, "token").or_else(|| header_token(request.headers()));
    if !token_ok(&shared, presented.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "invalid or missing token").into_response();
    }
    let client = query_param(&query, "client")
        .or_else(|| client_id(request.headers()))
        .unwrap_or_else(|| "anonymous".to_string());
    let since = query_param(&query, "since").and_then(|value| value.parse::<u64>().ok());
    let subscribed = shared.bus.subscribe(&client, since);
    let subscription_id = subscribed.id;
    let mut replay = subscribed.replay;
    let resync = subscribed.resync;
    let live = subscribed.live;

    let first = if resync {
        vec![EventRecordOwned {
            seq: None,
            topic: "resync".to_string(),
            data: json!({"reason": "since fell out of the replay window"}),
        }]
    } else {
        replay
            .drain(..)
            .map(|record| EventRecordOwned {
                seq: Some(record.seq),
                topic: record.topic,
                data: record.data,
            })
            .collect()
    };

    let replay_stream = futures_util::stream::iter(
        first
            .into_iter()
            .map(|record| Ok::<Event, std::convert::Infallible>(to_event(record))),
    );
    let stream = Box::pin(replay_stream.chain(live_stream(live)));

    let guard_shared = Arc::clone(&shared);
    let guard = DisconnectGuard {
        shared: guard_shared,
        id: subscription_id,
    };
    Sse::new(WrappedStream {
        inner: stream,
        _guard: guard,
    })
    .keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(10))
            .text("keepalive"),
    )
    .into_response()
}

struct EventRecordOwned {
    seq: Option<u64>,
    topic: String,
    data: Value,
}

fn to_event(record: EventRecordOwned) -> Event {
    let mut event = Event::default().event(record.topic);
    if let Some(seq) = record.seq {
        event = event.id(seq.to_string());
    }
    event.data(record.data.to_string())
}

fn live_stream(
    live: tokio::sync::mpsc::UnboundedReceiver<crate::bus::EventRecord>,
) -> impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>> {
    // `unfold` owns the receiver; it ends the stream when the bus drops it.
    futures_util::stream::unfold(live, |mut live| async move {
        live.recv().await.map(|record| {
            (
                Ok(to_event(EventRecordOwned {
                    seq: Some(record.seq),
                    topic: record.topic,
                    data: record.data,
                })),
                live,
            )
        })
    })
}

/// Removes the bus subscription when the SSE stream is dropped, and cancels
/// the client's unfinished tasks when its last stream goes away.
struct DisconnectGuard {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for DisconnectGuard {
    fn drop(&mut self) {
        if let Some(client) = self.shared.bus.unsubscribe(self.id) {
            let _ = self.shared.disconnect_tx.send(client.clone());
        }
    }
}

struct WrappedStream {
    inner: std::pin::Pin<
        Box<
            dyn futures_util::Stream<Item = Result<Event, std::convert::Infallible>>
                + Send
                + 'static,
        >,
    >,
    _guard: DisconnectGuard,
}

impl futures_util::Stream for WrappedStream {
    type Item = Result<Event, std::convert::Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}
