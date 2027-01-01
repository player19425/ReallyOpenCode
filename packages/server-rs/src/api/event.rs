//! `GET /api/event`: the server-sent event stream.

use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures_util::stream::Stream;
use serde::Deserialize;
use serde_json::Value;

use crate::events::EventBus;
use crate::state::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct EventQuery {
    /// Only send events of these types (plus the initial `server.connected`). Accepts repeated or comma-separated values.
    #[serde(default)]
    pub types: Option<String>,
}

fn parse_types(raw: &Option<String>) -> Option<Vec<String>> {
    raw.as_ref().map(|text| {
        text.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

pub async fn subscribe(
    State(state): State<AppState>,
    Query(query): Query<EventQuery>,
) -> impl IntoResponse {
    let filter = parse_types(&query.types);
    let mut rx = state.events().subscribe();
    let stream_id = EventBus::stream_id();
    let connected = EventBus::connected_event(&stream_id);
    let connected_text = connected.to_string();

    let stream = async_stream::stream! {
        yield Ok::<SseEvent, Infallible>(SseEvent::default().data(connected_text));
        loop {
            match rx.recv().await {
                Ok(payload) => {
                    if let Some(allowed) = &filter {
                        let event_type = serde_json::from_str::<Value>(&payload)
                            .ok()
                            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string));
                        let is_allowed = event_type
                            .as_deref()
                            .map(|t| t == "server.connected" || allowed.iter().any(|a| a == t))
                            .unwrap_or(false);
                        if !is_allowed {
                            continue;
                        }
                    }
                    yield Ok::<SseEvent, Infallible>(SseEvent::default().data(payload));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Slow consumer: drop the stream; clients resynchronize on the next server.connected.
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    let keep_alive = KeepAlive::new()
        .interval(Duration::from_secs(15))
        .text("keepalive");
    Sse::new(stream).keep_alive(keep_alive)
}

#[allow(dead_code)]
fn _assert_stream_trait<S: Stream<Item = Result<SseEvent, Infallible>> + Send>(_s: &S) {}
