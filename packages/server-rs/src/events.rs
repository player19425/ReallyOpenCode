//! Ephemeral event bus behind `GET /api/event`.
//!
//! Every event is a JSON frame `{ id, created, type, data, location?, durable? }` sent as SSE `data: <json>`. The
//! bus is fan-out and lossy for slow consumers (bounded broadcast channel), matching the TypeScript server contract.

use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

const CAPACITY: usize = 2048;

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<String>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CAPACITY);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }

    /// Subscribe a fresh stream. Sends `server.connected` first (with a random stream id).
    pub fn stream_id() -> String {
        crate::util::random_token(16)
    }

    pub fn connected_event(stream: &str) -> Value {
        crate::util::normalize_json_numbers(json!({
            "id": crate::util::new_id("evt"),
            "created": crate::util::now_ms(),
            "type": "server.connected",
            "data": { "stream": stream }
        }))
    }

    /// Build an event value, filling `id` and `created` if absent.
    pub fn make_event(
        event_type: &str,
        data: Value,
        location: Option<Value>,
        durable: Option<Value>,
    ) -> Value {
        let mut obj = Map::new();
        obj.insert("id".into(), json!(crate::util::new_id("evt")));
        obj.insert("created".into(), json!(crate::util::now_ms()));
        if let Some(loc) = location {
            obj.insert("location".into(), loc);
        }
        obj.insert("type".into(), json!(event_type));
        if let Some(d) = durable {
            obj.insert("durable".into(), d);
        }
        obj.insert("data".into(), data);
        Value::Object(obj)
    }

    /// Send an event to every current subscriber. Returns the event sent.
    pub fn emit(&self, event_type: &str, data: Value) -> Value {
        self.emit_full(event_type, data, None, None)
    }

    pub fn emit_full(
        &self,
        event_type: &str,
        data: Value,
        location: Option<Value>,
        durable: Option<Value>,
    ) -> Value {
        let event = Self::make_event(event_type, data, location, durable);
        self.publish(event.clone());
        event
    }

    pub fn publish(&self, event: Value) {
        let event = crate::util::normalize_json_numbers(event);
        if let Ok(text) = serde_json::to_string(&event) {
            // Ignore send errors: no subscribers is normal.
            let _ = self.tx.send(text);
        }
    }
}
