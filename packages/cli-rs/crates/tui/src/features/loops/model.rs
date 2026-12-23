//! Persisted loop records and their tolerant JSON shape.

use crate::prelude::*;

use super::parse::Cadence;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Active,
    Paused,
    Completed,
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
        }
    }

    fn from_value(value: Option<&Value>) -> Self {
        match value.and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
            Some("active") => Self::Active,
            Some("paused") => Self::Paused,
            Some("completed") | Some("complete") => Self::Completed,
            Some("stopped") | Some("cleared") => Self::Stopped,
            Some(other) => {
                let _ = other;
                Self::Stopped
            }
            None => Self::Active,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    AwaitingDelivery,
    AwaitingIdle,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::AwaitingDelivery => "awaiting_delivery",
            Self::AwaitingIdle => "awaiting_idle",
        }
    }

    fn from_value(phase: Option<&Value>, awaiting: Option<&Value>, has_iteration: bool) -> Self {
        if let Some(phase) = phase.and_then(Value::as_str) {
            return match phase.to_ascii_lowercase().as_str() {
                "awaiting_delivery" | "delivery" => Self::AwaitingDelivery,
                "awaiting_idle" | "awaiting_turn" | "idle_turn" => Self::AwaitingIdle,
                _ => Self::Idle,
            };
        }
        match awaiting {
            Some(Value::Bool(true)) => {
                if has_iteration {
                    Self::AwaitingDelivery
                } else {
                    Self::Idle
                }
            }
            Some(Value::String(value)) => match value.to_ascii_lowercase().as_str() {
                "delivery" | "awaiting_delivery" => Self::AwaitingDelivery,
                "idle" | "awaiting_idle" | "turn" => Self::AwaitingIdle,
                _ => Self::Idle,
            },
            _ => Self::Idle,
        }
    }
}

/// One session's loop.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub id: String,
    pub session_id: String,
    pub prompt: String,
    pub cadence: Cadence,
    pub status: Status,
    /// Completed iterations.
    pub iteration: u32,
    pub max_iterations: Option<u32>,
    /// The client-minted message ID of the iteration in flight.
    pub current_iteration_id: Option<String>,
    pub phase: Phase,
    pub next_due_ms: Option<i64>,
    pub due_now: bool,
    /// Completed turns since the loop last fired (turns cadence).
    pub turns_since_fire: u32,
    pub last_outcome: Option<String>,
    pub last_error: Option<String>,
    /// Pause or interrupt reason, shown in the dialog.
    pub reason: Option<String>,
    pub failure_count: u32,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub runner_id: String,
    pub heartbeat_ms: i64,
}

impl Record {
    pub fn cadence_label(&self) -> String {
        self.cadence.label()
    }

    pub fn status_label(&self) -> &'static str {
        match self.status {
            Status::Active => "active",
            Status::Paused => "paused",
            Status::Completed => "completed",
            Status::Stopped => "stopped",
        }
    }

    pub fn to_value(&self) -> Value {
        let cadence = match &self.cadence {
            Cadence::End => json!("end"),
            Cadence::Once => json!("once"),
            Cadence::Turns { every } => json!({ "turns": { "every": every } }),
            Cadence::Time { interval_ms } => json!({ "time": { "interval_ms": interval_ms } }),
        };
        json!({
            "id": self.id,
            "session_id": self.session_id,
            "prompt": self.prompt,
            "cadence": cadence,
            "status": self.status.as_str(),
            "iteration": self.iteration,
            "max_iterations": self.max_iterations,
            "current_iteration_id": self.current_iteration_id,
            "phase": self.phase.as_str(),
            "awaiting": self.phase != Phase::Idle,
            "next_due_ms": self.next_due_ms,
            "due_now": self.due_now,
            "turns_since_fire": self.turns_since_fire,
            "last_outcome": self.last_outcome,
            "last_error": self.last_error,
            "reason": self.reason,
            "failure_count": self.failure_count,
            "created_at_ms": self.created_at_ms,
            "updated_at_ms": self.updated_at_ms,
            "runner_id": self.runner_id,
            "heartbeat_ms": self.heartbeat_ms,
        })
    }

    pub fn from_value(session: &str, value: &Value) -> Option<Self> {
        if !value.is_object() {
            return None;
        }
        let session_id = value
            .get("session_id")
            .or_else(|| value.get("sessionID"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or(session)
            .to_owned();
        if session_id.is_empty() {
            return None;
        }
        let prompt = value.get("prompt").and_then(Value::as_str).unwrap_or_default().to_owned();
        if prompt.is_empty() {
            return None;
        }
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("loop_{}", opencode_api::id::ascending()));
        let cadence = parse_cadence(value.get("cadence"));
        let status = Status::from_value(value.get("status"));
        let iteration = number(value.get("iteration")).unwrap_or(0).max(0) as u32;
        let max_iterations = number(value.get("max_iterations"))
            .or_else(|| number(value.get("max")))
            .filter(|max| *max > 0)
            .map(|max| max.min(u64::from(u32::MAX)) as u32);
        let current_iteration_id = value
            .get("current_iteration_id")
            .or_else(|| value.get("currentIterationID"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let phase = Phase::from_value(value.get("phase"), value.get("awaiting"), current_iteration_id.is_some());
        let next_due_ms = number(value.get("next_due_ms")).or_else(|| number(value.get("nextDueMs"))).map(|n| n as i64);
        let due_now = value.get("due_now").and_then(Value::as_bool).unwrap_or(false);
        let turns_since_fire = number(value.get("turns_since_fire")).unwrap_or(0).min(u64::from(u32::MAX)) as u32;
        let last_outcome = string(value.get("last_outcome"));
        let last_error = string(value.get("last_error"));
        let reason = string(value.get("reason"));
        let failure_count = number(value.get("failure_count")).unwrap_or(0).min(u64::from(u32::MAX)) as u32;
        let updated_at_ms = number(value.get("updated_at_ms"))
            .or_else(|| number(value.get("updated_at")))
            .map(|value| value as i64)
            .unwrap_or(0);
        let created_at_ms = number(value.get("created_at_ms"))
            .or_else(|| number(value.get("created_at")))
            .map(|value| value as i64)
            .unwrap_or(updated_at_ms);
        let runner_id = value.get("runner_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let heartbeat_ms = number(value.get("heartbeat_ms")).unwrap_or(updated_at_ms as u64) as i64;
        Some(Self {
            id,
            session_id,
            prompt,
            cadence,
            status,
            iteration,
            max_iterations,
            current_iteration_id,
            phase,
            next_due_ms,
            due_now,
            turns_since_fire,
            last_outcome,
            last_error,
            reason,
            failure_count,
            created_at_ms,
            updated_at_ms,
            runner_id,
            heartbeat_ms,
        })
    }

    /// A short line for the dock: `↻ loop · every 2 turns · iteration 3 · next in 12s`.
    pub fn dock_detail(&self, now: i64) -> String {
        let mut parts = vec![self.cadence_label()];
        if self.max_iterations.is_some() {
            parts.push(format!("iteration {}/{}", self.iteration, self.max_iterations.unwrap_or_default()));
        } else {
            parts.push(format!("iteration {}", self.iteration));
        }
        let state = match self.status {
            Status::Paused => {
                if self.reason.as_deref() == Some("paused after user interrupt") {
                    "paused (user interrupt)".to_owned()
                } else {
                    "paused".to_owned()
                }
            }
            Status::Completed => "completed".to_owned(),
            Status::Stopped => "stopped".to_owned(),
            Status::Active => match self.phase {
                Phase::AwaitingDelivery => "working".to_owned(),
                Phase::AwaitingIdle => "waiting for turn".to_owned(),
                Phase::Idle => {
                    if self.due_now {
                        "due now".to_owned()
                    } else if let Some(due) = self.next_due_ms {
                        let left = due.saturating_sub(now);
                        if left > 0 { format!("next in {}", format_countdown(left)) } else { "due now".to_owned() }
                    } else if matches!(self.cadence, Cadence::Time { .. }) {
                        "scheduled".to_owned()
                    } else {
                        "waiting".to_owned()
                    }
                }
            },
        };
        parts.push(state);
        parts.join(" · ")
    }

    /// The dialog's multi-line details.
    pub fn dialog_summary(&self, now: i64) -> String {
        let mut lines = Vec::new();
        lines.push(format!("session: {}", self.session_id));
        lines.push(format!("status: {}", self.status_label()));
        lines.push(format!("cadence: {}", self.cadence_label()));
        if let Some(max) = self.max_iterations {
            lines.push(format!("iteration: {} / {max}", self.iteration));
        } else {
            lines.push(format!("iteration: {}", self.iteration));
        }
        let awaiting = match self.phase {
            Phase::Idle => "idle".to_owned(),
            Phase::AwaitingDelivery => {
                let id = self.current_iteration_id.as_deref().unwrap_or("unknown");
                format!("awaiting delivery ({id})")
            }
            Phase::AwaitingIdle => {
                let id = self.current_iteration_id.as_deref().unwrap_or("unknown");
                format!("awaiting turn end ({id})")
            }
        };
        lines.push(format!("state: {awaiting}"));
        if let Some(due) = self.next_due_ms {
            let left = due.saturating_sub(now);
            if left > 0 {
                lines.push(format!("next due: in {}", format_countdown(left)));
            } else {
                lines.push("next due: due now".to_owned());
            }
        }
        if let Some(outcome) = &self.last_outcome {
            lines.push(format!("last outcome: {outcome}"));
        }
        if let Some(error) = &self.last_error {
            lines.push(format!("last error: {error}"));
        }
        if let Some(reason) = &self.reason {
            lines.push(format!("reason: {reason}"));
        }
        lines.push(format!("prompt: {}", self.prompt.replace('\n', " ")));
        lines.join("\n")
    }
}

pub fn format_countdown(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let seconds = (ms + 999) / 1_000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    if minutes < 60 {
        if seconds == 0 {
            return format!("{minutes}m");
        }
        return format!("{minutes}m{seconds}s");
    }
    let hours = minutes / 60;
    let minutes = minutes % 60;
    if minutes == 0 { format!("{hours}h") } else { format!("{hours}h{minutes}m") }
}

fn string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_owned)
}

fn number(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64().or_else(|| number.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64)),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn parse_cadence(value: Option<&Value>) -> Cadence {
    let Some(value) = value else { return Cadence::End };
    if let Some(text) = value.as_str() {
        return match text.to_ascii_lowercase().as_str() {
            "once" | "finish" => Cadence::Once,
            "turns" | "time" => Cadence::End,
            _ => Cadence::End,
        };
    }
    let Some(object) = value.as_object() else { return Cadence::End };
    if let Some(turns) = object.get("turns") {
        if let Some(every) = number(Some(turns)).filter(|n| *n > 0) {
            return Cadence::Turns { every: every.min(u64::from(u32::MAX)) as u32 };
        }
        if let Some(every) = turns.get("every").and_then(Value::as_u64).filter(|n| *n > 0) {
            return Cadence::Turns { every: every.min(u64::from(u32::MAX)) as u32 };
        }
    }
    if let Some(time) = object.get("time") {
        if let Some(ms) = number(Some(time)).filter(|n| *n > 0) {
            return Cadence::Time { interval_ms: ms };
        }
        if let Some(ms) = time
            .get("interval_ms")
            .or_else(|| time.get("intervalMs"))
            .or_else(|| time.get("ms"))
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
        {
            return Cadence::Time { interval_ms: ms };
        }
    }
    if let Some(every) = object.get("every").and_then(Value::as_u64).filter(|n| *n > 0) {
        return Cadence::Turns { every: every.min(u64::from(u32::MAX)) as u32 };
    }
    if let Some(ms) = object.get("interval_ms").and_then(Value::as_u64).filter(|n| *n > 0) {
        return Cadence::Time { interval_ms: ms };
    }
    Cadence::End
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Record {
        Record {
            id: "loop_1".into(),
            session_id: "ses_a".into(),
            prompt: "keep going".into(),
            cadence: Cadence::Turns { every: 2 },
            status: Status::Active,
            iteration: 1,
            max_iterations: Some(3),
            current_iteration_id: Some("msg_1".into()),
            phase: Phase::AwaitingDelivery,
            next_due_ms: None,
            due_now: false,
            turns_since_fire: 0,
            last_outcome: Some("succeeded".into()),
            last_error: None,
            reason: None,
            failure_count: 0,
            created_at_ms: 100,
            updated_at_ms: 200,
            runner_id: "runner".into(),
            heartbeat_ms: 200,
        }
    }

    #[test]
    fn records_round_trip_through_json() {
        for cadence in
            [Cadence::End, Cadence::Once, Cadence::Turns { every: 2 }, Cadence::Time { interval_ms: 300_000 }]
        {
            let mut record = sample();
            record.cadence = cadence;
            let value = record.to_value();
            let parsed = Record::from_value("ses_a", &value).unwrap();
            assert_eq!(parsed, record);
        }
    }

    #[test]
    fn records_tolerate_missing_unknown_and_legacy_fields() {
        let value = json!({
            "prompt": "hi", "cadence": "every-unknown?",
            "max_iterations": 2, "someFutureField": { "x": 1 },
            "updated_at": 50
        });
        let record = Record::from_value("ses_b", &value).unwrap();
        assert_eq!(record.session_id, "ses_b");
        assert_eq!(record.cadence, Cadence::End);
        assert_eq!(record.max_iterations, Some(2));
        assert_eq!(record.status, Status::Active);
        assert_eq!(record.iteration, 0);
        assert_eq!(record.phase, Phase::Idle);
        assert_eq!(record.updated_at_ms, 50);
        assert!(Record::from_value("ses_b", &json!({})).is_none());
    }

    #[test]
    fn cadence_and_phase_json_shapes_match_the_contract() {
        let mut record = sample();
        record.cadence = Cadence::Time { interval_ms: 5_000 };
        let value = record.to_value();
        assert_eq!(value["cadence"], json!({ "time": { "interval_ms": 5_000 } }));
        assert_eq!(value["status"], json!("active"));
        assert_eq!(value["phase"], json!("awaiting_delivery"));
        record.cadence = Cadence::Turns { every: 4 };
        assert_eq!(record.to_value()["cadence"], json!({ "turns": { "every": 4 } }));
        record.cadence = Cadence::End;
        assert_eq!(record.to_value()["cadence"], json!("end"));
        record.cadence = Cadence::Once;
        assert_eq!(record.to_value()["cadence"], json!("once"));
    }
}
